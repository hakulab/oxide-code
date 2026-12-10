use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};

use crate::{DisplayBlock, ToolDisplay, ToolError, ToolOutput};

/// Returns the path to a test fixture script under `tests/fixtures/`.
pub(crate) fn fixture_script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// Polls until `path` contains a valid PID written by a test fixture subprocess.
pub(crate) async fn wait_for_pid_file(path: &Path) -> Pid {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(pid) = raw.trim().parse::<i32>()
            && let Some(pid) = Pid::from_raw(pid)
        {
            return pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for pid file {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Asserts that process `pid` exits within 500ms.
pub(crate) async fn assert_process_exits(pid: Pid, context: &str) {
    for _ in 0..50 {
        if matches!(test_kill_process(pid), Err(Errno::SRCH)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{context}: process {} still alive", pid.as_raw_nonzero());
}

/// Joins labeled snapshot cases with `=== <label> ===` headers.
pub(crate) fn format_snapshot_matrix<'a>(
    cases: impl IntoIterator<Item = (&'a str, String)>,
) -> String {
    let mut out = String::new();
    for (idx, (label, body)) in cases.into_iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        _ = writeln!(out, "=== {label} ===");
        out.push_str(body.trim_end_matches('\n'));
        out.push('\n');
    }
    out
}

/// Renders a [`ToolOutput`] into a human-readable snapshot representation with literal newlines.
pub(crate) fn format_tool_output(output: &ToolOutput) -> String {
    let mut out = String::new();
    let status = if output.is_error { "error" } else { "ok" };
    _ = writeln!(out, "status: {status}");

    if output.content.is_empty() {
        out.push_str("content: <empty>\n");
    } else {
        out.push_str("content:\n");
        write_indented_lines(&mut out, "  ", &output.content);
    }

    if let Some(display) = &output.display {
        write_display(&mut out, display);
    }

    out
}

/// Renders a [`ToolError`] with its structured variant name and display message.
pub(crate) fn format_tool_error(err: &ToolError) -> String {
    let kind = match err {
        ToolError::InvalidArgs(_) => "invalid_args",
        ToolError::Io(_) => "io",
        ToolError::PreconditionFailed(_) => "precondition_failed",
    };
    format!("error ({kind}): {err}")
}

fn write_display(out: &mut String, display: &ToolDisplay) {
    out.push_str("display:\n");
    if let Some(summary) = &display.summary {
        _ = writeln!(out, "  summary: {summary}");
    }
    if let Some(preview) = &display.preview {
        _ = writeln!(out, "  preview: {preview}");
    }
    for (idx, block) in display.blocks.iter().enumerate() {
        write_display_block(out, idx, block);
    }
}

fn write_display_block(out: &mut String, idx: usize, block: &DisplayBlock) {
    match block {
        DisplayBlock::Code {
            lang,
            title,
            start_line,
            content,
            truncated,
            omitted_lines,
        } => {
            let mut meta = Vec::new();
            if let Some(lang) = lang {
                meta.push(format!("lang={lang}"));
            }
            if let Some(title) = title {
                meta.push(format!("title={title}"));
            }
            if let Some(start_line) = start_line {
                meta.push(format!("start_line={start_line}"));
            }
            push_truncation_meta(&mut meta, *truncated, *omitted_lines);
            write_block_header(out, idx, "code", &meta);
            write_indented_lines(out, "    ", content);
        }

        DisplayBlock::Diff {
            path,
            lang,
            additions,
            deletions,
            content,
            truncated,
            omitted_lines,
        } => {
            let mut meta = Vec::new();
            if let Some(path) = path {
                meta.push(format!("path={path}"));
            }
            if let Some(lang) = lang {
                meta.push(format!("lang={lang}"));
            }
            if let (Some(add), Some(del)) = (additions, deletions) {
                meta.push(format!("+{add} -{del}"));
            } else {
                if let Some(add) = additions {
                    meta.push(format!("+{add}"));
                }
                if let Some(del) = deletions {
                    meta.push(format!("-{del}"));
                }
            }
            push_truncation_meta(&mut meta, *truncated, *omitted_lines);
            write_block_header(out, idx, "diff", &meta);
            write_indented_lines(out, "    ", content);
        }

        DisplayBlock::Markdown {
            title,
            content,
            truncated,
            omitted_lines,
        } => {
            let mut meta = Vec::new();
            if let Some(title) = title {
                meta.push(format!("title={title}"));
            }
            push_truncation_meta(&mut meta, *truncated, *omitted_lines);
            write_block_header(out, idx, "markdown", &meta);
            write_indented_lines(out, "    ", content);
        }

        DisplayBlock::Fields { title, fields } => {
            let mut meta = Vec::new();
            if let Some(title) = title {
                meta.push(format!("title={title}"));
            }
            write_block_header(out, idx, "fields", &meta);
            for field in fields {
                _ = writeln!(out, "    {}: {}", field.key, field.value);
            }
        }

        DisplayBlock::Text {
            title,
            content,
            is_error,
            truncated,
            omitted_lines,
        } => {
            let mut meta = Vec::new();
            if let Some(title) = title {
                meta.push(format!("title={title}"));
            }
            if *is_error {
                meta.push("is_error=true".into());
            }
            push_truncation_meta(&mut meta, *truncated, *omitted_lines);
            write_block_header(out, idx, "text", &meta);
            write_indented_lines(out, "    ", content);
        }
    }
}

fn push_truncation_meta(meta: &mut Vec<String>, truncated: bool, omitted_lines: Option<usize>) {
    if truncated {
        meta.push("truncated=true".into());
    }
    if let Some(omitted) = omitted_lines {
        meta.push(format!("omitted_lines={omitted}"));
    }
}

fn write_block_header(out: &mut String, idx: usize, kind: &str, meta: &[String]) {
    if meta.is_empty() {
        _ = writeln!(out, "  block[{idx}]: {kind}");
    } else {
        let joined = meta.join(", ");
        _ = writeln!(out, "  block[{idx}]: {kind} ({joined})");
    }
}

fn write_indented_lines(out: &mut String, indent: &str, text: &str) {
    if text.is_empty() {
        _ = writeln!(out, "{indent}<empty>");
        return;
    }
    for line in text.lines() {
        if line.is_empty() {
            out.push('\n');
        } else {
            _ = writeln!(out, "{indent}{line}");
        }
    }
}
