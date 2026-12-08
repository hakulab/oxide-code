//! Built-in `bash` tool for executing shell commands with timeout and output truncation.

use std::collections::VecDeque;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use indoc::formatdoc;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;

use crate::message::ToolSpec;
use crate::tools::{MAX_OUTPUT_BYTES, TRUNCATION_NOTICE, Tool, ToolContext, ToolError, ToolOutput};

/// Default command timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Built-in tool that runs a shell command via `sh -c` in the context's working directory.
///
/// Terminates the direct shell process on timeout or cancellation.
#[derive(Debug, Default, Clone, Copy)]
pub struct BashTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashArgs {
    command: String,
    timeout_secs: Option<u64>,
}

#[async_trait]
impl Tool for BashTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "Execute a shell command via `sh -c` in the workspace directory.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command string to execute."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional timeout in seconds (defaults to 120)."
                    }
                },
                "required": ["command"]
            }),
            deferred: false,
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: BashArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

        let timeout_secs = args.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
        if timeout_secs == 0 {
            return Err(ToolError::InvalidArgs(
                "timeout_secs must be greater than 0".into(),
            ));
        }

        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(&args.command)
            .current_dir(&ctx.cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");

        let (status, stdout_bytes, (stderr_bytes, stderr_truncated)) =
            tokio::time::timeout(Duration::from_secs(timeout_secs), async {
                let (stdout_res, stderr_res, status_res) = tokio::join!(
                    read_bounded(stdout, MAX_OUTPUT_BYTES + 1),
                    read_bounded_tail(stderr, MAX_OUTPUT_BYTES),
                    child.wait(),
                );
                Ok::<_, std::io::Error>((status_res?, stdout_res?, stderr_res?))
            })
            .await
            .map_err(|_| ToolError::Timeout(timeout_secs))??;

        let stdout = String::from_utf8_lossy(&stdout_bytes);
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let content = format_bounded_output(
            &stdout,
            &stderr,
            stderr_truncated,
            status.code(),
            MAX_OUTPUT_BYTES,
        );

        Ok(ToolOutput {
            content,
            is_error: !status.success(),
        })
    }
}

async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if buf.len() < limit {
            let remaining = limit - buf.len();
            let to_copy = n.min(remaining);
            buf.extend_from_slice(&chunk[..to_copy]);
        }
    }
    Ok(buf)
}

async fn read_bounded_tail<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut buf = VecDeque::with_capacity(limit.min(8192));
    let mut truncated = false;
    let mut chunk = vec![0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let slice = &chunk[..n];
        if limit == 0 {
            truncated = true;
            continue;
        }
        if slice.len() >= limit {
            if !buf.is_empty() || slice.len() > limit {
                truncated = true;
            }
            buf.clear();
            buf.extend(&slice[slice.len() - limit..]);
        } else {
            let overflow = (buf.len() + slice.len()).saturating_sub(limit);
            if overflow > 0 {
                buf.drain(..overflow);
                truncated = true;
            }
            buf.extend(slice);
        }
    }
    Ok((Vec::from(buf), truncated))
}

fn format_bounded_output(
    stdout: &str,
    stderr: &str,
    stderr_truncated: bool,
    exit_code: Option<i32>,
    max_bytes: usize,
) -> String {
    let full = format_output(stdout, stderr, exit_code);
    if !stderr_truncated && full.len() <= max_bytes {
        return full;
    }

    let status_line = format_status_line(exit_code);
    let footer_len = status_line.as_ref().map_or(0, |s| s.len() + 1);
    let body_budget = max_bytes.saturating_sub(footer_len);

    let mut body = match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) => {
            let overhead = "stdout:\n".len() + "\nstderr:\n".len();
            let content_budget = body_budget.saturating_sub(overhead);
            let stderr_cap = (content_budget / 2).max(content_budget.saturating_sub(stdout.len()));
            let stderr_part = truncate_utf8_tail(stderr, stderr_cap, stderr_truncated);
            let stdout_cap = content_budget.saturating_sub(stderr_part.len());
            let stdout_part = truncate_utf8(stdout, stdout_cap);
            formatdoc! {"
                stdout:
                {stdout_part}
                stderr:
                {stderr_part}"
            }
        }

        (false, true) => truncate_utf8(stdout, body_budget),

        (true, false) => {
            let stderr_cap = body_budget.saturating_sub("stderr:\n".len());
            format!(
                "stderr:\n{}",
                truncate_utf8_tail(stderr, stderr_cap, stderr_truncated)
            )
        }

        (true, true) => String::new(),
    };

    append_status_line(&mut body, status_line.as_deref());

    body
}

fn format_output(stdout: &str, stderr: &str, exit_code: Option<i32>) -> String {
    let mut body = match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) => formatdoc! {"
            stdout:
            {stdout}
            stderr:
            {stderr}"
        },
        (false, true) => stdout.to_owned(),
        (true, false) => format!("stderr:\n{stderr}"),
        (true, true) => String::new(),
    };

    let status_line = format_status_line(exit_code);
    append_status_line(&mut body, status_line.as_deref());

    body
}

fn format_status_line(exit_code: Option<i32>) -> Option<String> {
    match exit_code {
        Some(0) => None,
        Some(code) => Some(format!("[exit status: {code}]")),
        None => Some("[terminated by signal]".to_owned()),
    }
}

fn append_status_line(body: &mut String, status_line: Option<&str>) {
    if let Some(status) = status_line {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(status);
    }
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }

    let end = input.floor_char_boundary(max_bytes);
    let mut truncated = input[..end].to_owned();
    truncated.push_str(TRUNCATION_NOTICE);
    truncated
}

fn truncate_utf8_tail(input: &str, max_bytes: usize, already_truncated: bool) -> String {
    if !already_truncated && input.len() <= max_bytes {
        return input.to_owned();
    }

    let start = input.ceil_char_boundary(input.len().saturating_sub(max_bytes));
    format!("... [stderr truncated]\n{}", &input[start..])
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn bash_captures_stdout_stderr_and_exit_status() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = BashTool;

        let ok = tool
            .execute(&ctx, json!({ "command": "printf 'hello\\n'" }))
            .await
            .unwrap();
        assert!(!ok.is_error);
        assert_eq!(ok.content, "hello\n");

        let fail = tool
            .execute(
                &ctx,
                json!({ "command": "printf 'out\\n'; printf 'err\\n' >&2; exit 7" }),
            )
            .await
            .unwrap();
        assert!(fail.is_error);
        assert!(fail.content.contains("stdout:\nout\n"));
        assert!(fail.content.contains("stderr:\nerr\n"));
        assert!(fail.content.contains("[exit status: 7]"));
    }

    #[tokio::test]
    async fn bash_enforces_timeout() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = BashTool;

        let err = tool
            .execute(&ctx, json!({ "command": "sleep 5", "timeout_secs": 1 }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Timeout(1)));
    }

    #[tokio::test]
    async fn bash_rejects_invalid_args() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = BashTool;

        let cases = [
            ("missing command", json!({})),
            (
                "zero timeout",
                json!({ "command": "true", "timeout_secs": 0 }),
            ),
            (
                "unknown field",
                json!({ "command": "echo hi", "extra": true }),
            ),
        ];
        for (label, args) in cases {
            let err = tool.execute(&ctx, args).await.expect_err(label);
            assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
        }
    }

    #[tokio::test]
    async fn bash_preserves_stderr_tail_beyond_output_limit() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = BashTool;
        let sentinel = "UNIQUE_STDERR_TAIL_SENTINEL_98765";

        let out = tool
            .execute(
                &ctx,
                json!({
                    "command": format!(
                        "awk 'BEGIN {{ for (i = 0; i < 9000; i++) printf \"0123456789\\n\" }}' >&2; printf '{sentinel}\\n' >&2; exit 1"
                    )
                }),
            )
            .await
            .unwrap();

        assert!(out.is_error);
        assert!(out.content.contains("... [stderr truncated]\n"));
        assert!(out.content.contains(sentinel));
        assert!(out.content.ends_with("[exit status: 1]"));
    }

    #[tokio::test]
    async fn read_bounded_stops_buffering_at_limit() {
        let data = vec![b'a'; 20_000];
        let out = read_bounded(data.as_slice(), 100).await.unwrap();
        assert_eq!(out.len(), 100);
        assert!(out.iter().all(|&b| b == b'a'));
    }

    #[tokio::test]
    async fn read_bounded_tail_keeps_last_bytes_and_reports_truncation() {
        let (small, small_truncated) = read_bounded_tail(b"hello".as_slice(), 10).await.unwrap();
        assert_eq!(small, b"hello");
        assert!(!small_truncated);

        let (exact, exact_truncated) = read_bounded_tail(b"hello".as_slice(), 5).await.unwrap();
        assert_eq!(exact, b"hello");
        assert!(!exact_truncated);

        let mut data = vec![b'x'; 20_000];
        data.extend_from_slice(b"TAIL_END");
        let (tail, truncated) = read_bounded_tail(data.as_slice(), 16).await.unwrap();
        assert!(truncated);
        assert_eq!(tail, b"xxxxxxxxTAIL_END");

        let (empty, zero_truncated) = read_bounded_tail(b"abc".as_slice(), 0).await.unwrap();
        assert_eq!(empty, b"");
        assert!(zero_truncated);
    }

    #[test]
    fn format_output_handles_stderr_only_signals_and_missing_newline() {
        assert_eq!(format_output("", "", Some(0)), "");
        assert_eq!(format_output("", "oops", Some(0)), "stderr:\noops");
        assert_eq!(
            format_output("partial", "", Some(1)),
            "partial\n[exit status: 1]"
        );
        assert_eq!(
            format_output("", "boom\n", None),
            "stderr:\nboom\n[terminated by signal]"
        );
    }

    #[test]
    fn truncate_utf8_respects_char_boundaries() {
        // 2-byte UTF-8 characters ("é" is 2 bytes).
        let text = "é".repeat(10);
        let truncated = truncate_utf8(&text, 5);
        assert_eq!(truncated, format!("éé{TRUNCATION_NOTICE}"));

        // 3-byte UTF-8 characters ("中" is 3 bytes).
        let cjk = "中".repeat(10);
        let truncated_cjk = truncate_utf8(&cjk, 5);
        assert_eq!(truncated_cjk, format!("中{TRUNCATION_NOTICE}"));
    }

    #[test]
    fn format_bounded_output_preserves_stderr_and_exit_status_when_stdout_is_large() {
        let large_stdout = "x".repeat(MAX_OUTPUT_BYTES + 4096);
        let out = format_bounded_output(
            &large_stdout,
            "fatal: something broke\n",
            false,
            Some(2),
            MAX_OUTPUT_BYTES,
        );
        assert!(out.contains(TRUNCATION_NOTICE));
        assert!(out.contains("stderr:\nfatal: something broke\n"));
        assert!(out.ends_with("[exit status: 2]"));

        // Large stderr alone also preserves its tail and exit status.
        let large_stderr = format!("{}tail-error\n", "e".repeat(1024));
        let err_only = format_bounded_output("", &large_stderr, false, Some(1), 128);
        assert!(err_only.contains("tail-error"));
        assert!(err_only.ends_with("[exit status: 1]"));
    }
}
