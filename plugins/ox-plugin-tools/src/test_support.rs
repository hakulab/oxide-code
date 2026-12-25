use std::fmt::Write as _;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use ox_protocol::plugin::FileChangeSnapshot;
use tempfile::{TempDir, tempdir};

use crate::{DisplayBlock, ToolDisplay, ToolError, ToolOutput};

/// Restores `0o755` permissions on drop so panics never leak unreadable directories.
pub(crate) struct UnreadableDirGuard {
    path: PathBuf,
}

impl UnreadableDirGuard {
    /// Creates a `0o000` directory at `path`, returning `None` when the current process can still
    /// read it (for example, as root).
    pub(crate) fn create(path: PathBuf) -> Option<Self> {
        fs::create_dir(&path).expect("create locked dir");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("chmod 0000");
        let guard = Self { path };
        if fs::read_dir(&guard.path).is_ok() {
            return None;
        }
        Some(guard)
    }
}

impl Drop for UnreadableDirGuard {
    fn drop(&mut self) {
        _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o755));
    }
}

/// Removes any staged pre-edit snapshot temporary files recorded in `file_changes`.
pub(crate) fn cleanup_file_changes(file_changes: &[FileChangeSnapshot]) {
    for change in file_changes {
        if let Some(path) = &change.staged_pre_path {
            _ = fs::remove_file(path);
        }
    }
}

/// Removes any staged pre-edit snapshot temporary files attached to `output`.
pub(crate) fn cleanup_staged_snapshots(output: &ToolOutput) {
    cleanup_file_changes(&output.file_changes);
}

/// Creates a temporary directory with the shared bash fixture so commands and display summaries
/// stay independent of the checkout path.
pub(crate) fn bash_fixture_dir() -> TempDir {
    let dir = tempdir().expect("tempdir");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/command.sh");
    fs::copy(fixture, dir.path().join("command.sh")).expect("copy shell fixture");
    dir
}

/// Parameters for invoking `tests/fixtures/wait_for_release.sh`.
#[derive(Default)]
pub(crate) struct WaitForRelease<'a> {
    pub(crate) before_stdout: Option<&'a str>,
    pub(crate) before_stderr: Option<&'a str>,
    pub(crate) before_file: Option<&'a Path>,
    pub(crate) ready: Option<&'a Path>,
    pub(crate) after_stdout: Option<&'a str>,
    pub(crate) after_stderr: Option<&'a str>,
}

/// Builds a shell command running `tests/fixtures/wait_for_release.sh` with properly quoted paths.
pub(crate) fn wait_for_release_command(release: &Path, opts: &WaitForRelease<'_>) -> String {
    let quote_str = |value: &str| format!("'{}'", value.replace('\'', r"'\''"));
    let quote_path = |path: &Path| quote_str(&path.to_string_lossy());
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/wait_for_release.sh");

    let mut parts = vec!["sh".to_owned(), quote_path(&fixture)];
    if let Some(text) = opts.before_stdout {
        parts.push("--before-stdout".to_owned());
        parts.push(quote_str(text));
    }
    if let Some(text) = opts.before_stderr {
        parts.push("--before-stderr".to_owned());
        parts.push(quote_str(text));
    }
    if let Some(path) = opts.before_file {
        parts.push("--before-file".to_owned());
        parts.push(quote_path(path));
    }
    if let Some(path) = opts.ready {
        parts.push("--ready".to_owned());
        parts.push(quote_path(path));
    }
    if let Some(text) = opts.after_stdout {
        parts.push("--after-stdout".to_owned());
        parts.push(quote_str(text));
    }
    if let Some(text) = opts.after_stderr {
        parts.push("--after-stderr".to_owned());
        parts.push(quote_str(text));
    }
    parts.push("--".to_owned());
    parts.push(quote_path(release));
    parts.join(" ")
}

pub(crate) fn display_field<'a>(output: &'a ToolOutput, key: &str) -> &'a str {
    let display = output.display.as_ref().expect("bash display");
    for block in &display.blocks {
        if let DisplayBlock::Fields { fields, .. } = block
            && let Some(field) = fields.iter().find(|field| field.key == key)
        {
            return &field.value;
        }
    }
    panic!("missing bash display field: {key}");
}

/// Asserts that `err` is [`ToolError::PathIo`] matching `expected_path` and `expected_kind`, and
/// that its display output starts with `I/O error: <expected_path>: `.
pub(crate) fn assert_path_io_error(
    err: &ToolError,
    expected_path: &str,
    expected_kind: io::ErrorKind,
) {
    assert_path_io_error_inner(None, err, expected_path, expected_kind);
}

/// Asserts [`assert_path_io_error`] with a case label included in panic messages.
pub(crate) fn assert_path_io_error_case(
    label: &str,
    err: &ToolError,
    expected_path: &str,
    expected_kind: io::ErrorKind,
) {
    assert_path_io_error_inner(Some(label), err, expected_path, expected_kind);
}

fn assert_path_io_error_inner(
    label: Option<&str>,
    err: &ToolError,
    expected_path: &str,
    expected_kind: io::ErrorKind,
) {
    let prefix = label.map_or_else(String::new, |label| format!("case `{label}`: "));
    assert!(
        matches!(
            err,
            ToolError::PathIo { path, source }
                if path == expected_path && source.kind() == expected_kind
        ),
        "{prefix}expected PathIo({expected_path:?}, {expected_kind:?}), got {err:?}"
    );
    let rendered = err.to_string();
    let expected_prefix = format!("I/O error: {expected_path}: ");
    assert!(
        rendered.starts_with(&expected_prefix),
        "{prefix}expected rendered error starting with {expected_prefix:?}, got {rendered:?}"
    );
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
        ToolError::Cancelled => "cancelled",
        ToolError::InvalidArgs(_) => "invalid_args",
        ToolError::Io(_) => "io",
        ToolError::PathIo { .. } => "path_io",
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
            start_line,
            additions,
            deletions,
            content,
            truncated,
            omitted_lines,
            ..
        } => {
            let mut meta = Vec::new();
            if let Some(path) = path {
                meta.push(format!("path={path}"));
            }
            if let Some(lang) = lang {
                meta.push(format!("lang={lang}"));
            }
            if let Some(start_line) = start_line {
                meta.push(format!("start_line={start_line}"));
            }
            push_diff_stat_meta(&mut meta, *additions, *deletions);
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

fn push_diff_stat_meta(meta: &mut Vec<String>, additions: Option<usize>, deletions: Option<usize>) {
    match (additions, deletions) {
        (Some(add), Some(del)) => meta.push(format!("+{add} -{del}")),
        (Some(add), None) => meta.push(format!("+{add}")),
        (None, Some(del)) => meta.push(format!("-{del}")),
        (None, None) => {}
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
