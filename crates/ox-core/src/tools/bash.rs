//! Built-in `bash` tool for executing shell commands with timeout and output truncation.

use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;

use crate::message::ToolSpec;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput};

/// Default command timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Maximum combined output size in bytes before truncation.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

const TRUNCATION_NOTICE: &str = "\n... [output truncated]";

/// Built-in tool that runs a shell command via `sh -c` in the context's working directory.
#[derive(Debug, Default, Clone, Copy)]
pub struct BashTool;

#[derive(Debug, Deserialize)]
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
            .kill_on_drop(true);

        let output = tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output())
            .await
            .map_err(|_| ToolError::Timeout(timeout_secs))??;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format_output(&stdout, &stderr, output.status.code());
        let content = truncate_utf8(&combined, MAX_OUTPUT_BYTES);

        Ok(ToolOutput {
            content,
            is_error: !output.status.success(),
        })
    }
}

fn format_output(stdout: &str, stderr: &str, exit_code: Option<i32>) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) => format!("stdout:\n{stdout}\nstderr:\n{stderr}"),
        (false, true) => stdout.to_owned(),
        (true, false) => format!("stderr:\n{stderr}"),
        (true, true) => match exit_code {
            Some(0) => String::new(),
            Some(code) => format!("command exited with status {code}"),
            None => "command terminated by signal".to_owned(),
        },
    }
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }

    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }

    let mut truncated = input[..end].to_owned();
    truncated.push_str(TRUNCATION_NOTICE);
    truncated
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

    #[test]
    fn truncate_utf8_respects_char_boundaries() {
        let text = "a".repeat(100);
        let truncated = truncate_utf8(&text, 10);
        assert!(truncated.starts_with("aaaaaaaaaa"));
        assert!(truncated.ends_with(TRUNCATION_NOTICE));
    }
}
