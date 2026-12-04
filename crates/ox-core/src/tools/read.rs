//! Built-in `read` tool for reading line-numbered file contents.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, BufReader};

use crate::message::ToolSpec;
use crate::tools::{MAX_OUTPUT_BYTES, TRUNCATION_NOTICE, Tool, ToolContext, ToolError, ToolOutput};

/// Default maximum number of lines returned when `limit` is omitted.
pub const DEFAULT_MAX_LINES: usize = 2000;

/// Built-in tool that reads a file with 1-indexed line numbers and records the read.
#[derive(Debug, Default, Clone, Copy)]
pub struct ReadTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[async_trait]
impl Tool for ReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: "Read a file from disk with 1-indexed line numbers.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file to read (relative to cwd or absolute)."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-indexed starting line number."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional maximum number of lines to return."
                    }
                },
                "required": ["path"]
            }),
            deferred: false,
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: ReadArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

        if args.path.trim().is_empty() {
            return Err(ToolError::InvalidArgs("path must not be empty".into()));
        }
        if args.offset == Some(0) {
            return Err(ToolError::InvalidArgs(
                "offset must be a 1-indexed line number (>= 1)".into(),
            ));
        }
        if args.limit == Some(0) {
            return Err(ToolError::InvalidArgs("limit must be >= 1".into()));
        }

        let resolved = ctx.resolve_path(&args.path);
        // Record the metadata stamp before reading so concurrent writes are detected as drift.
        ctx.file_tracker.record_read(&resolved)?;

        let file = tokio::fs::File::open(&resolved).await?;
        let mut lines = BufReader::new(file).lines();

        let start_idx = args.offset.unwrap_or(1).saturating_sub(1);
        let max_lines = args.limit.unwrap_or(DEFAULT_MAX_LINES);
        let mut output = String::new();
        let mut line_idx = 0usize;
        let mut collected = 0usize;
        let mut truncated = false;

        while let Some(line) = lines.next_line().await? {
            if line_idx < start_idx {
                line_idx += 1;
                continue;
            }
            if collected >= max_lines {
                if args.limit.is_none() {
                    truncated = true;
                }
                break;
            }

            let formatted = format!("{:>6}\t{line}", line_idx + 1);
            let separator_len = usize::from(!output.is_empty());
            if !output.is_empty()
                && output.len() + separator_len + formatted.len() > MAX_OUTPUT_BYTES
            {
                truncated = true;
                break;
            }
            if output.is_empty() && formatted.len() > MAX_OUTPUT_BYTES {
                let end = formatted.floor_char_boundary(MAX_OUTPUT_BYTES);
                output.push_str(&formatted[..end]);
                truncated = true;
                break;
            }

            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(&formatted);
            line_idx += 1;
            collected += 1;
        }

        if truncated {
            output.push_str(TRUNCATION_NOTICE);
        }

        Ok(ToolOutput::ok(output))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use indoc::indoc;
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn read_full_and_sliced_file_records_tracker() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        fs::write(
            &file,
            indoc! {"
                alpha
                beta
                gamma
                delta
            "},
        )
        .unwrap();

        let ctx = ToolContext::new(dir.path());
        let tool = ReadTool;

        let full = tool
            .execute(&ctx, json!({ "path": "notes.txt" }))
            .await
            .unwrap();
        assert!(!full.is_error);
        assert_eq!(
            full.content,
            "     1\talpha\n     2\tbeta\n     3\tgamma\n     4\tdelta"
        );
        ctx.file_tracker.check_unchanged(&file).unwrap();

        let sliced = tool
            .execute(
                &ctx,
                json!({ "path": "notes.txt", "offset": 2, "limit": 2 }),
            )
            .await
            .unwrap();
        assert_eq!(sliced.content, "     2\tbeta\n     3\tgamma");
    }

    #[tokio::test]
    async fn read_rejects_empty_path_and_zero_offset_or_limit() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = ReadTool;

        let err = tool
            .execute(&ctx, json!({ "path": "   " }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));

        let err = tool
            .execute(&ctx, json!({ "path": "x.txt", "offset": 0 }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));

        let err = tool
            .execute(&ctx, json!({ "path": "x.txt", "limit": 0 }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    #[tokio::test]
    async fn read_handles_empty_file_and_offset_past_eof() {
        let dir = tempdir().unwrap();
        let empty = dir.path().join("empty.txt");
        fs::write(&empty, "").unwrap();
        let short = dir.path().join("short.txt");
        fs::write(&short, "one\ntwo\n").unwrap();

        let ctx = ToolContext::new(dir.path());
        let tool = ReadTool;

        let empty_out = tool
            .execute(&ctx, json!({ "path": "empty.txt" }))
            .await
            .unwrap();
        assert_eq!(empty_out.content, "");

        let past_eof = tool
            .execute(&ctx, json!({ "path": "short.txt", "offset": 10 }))
            .await
            .unwrap();
        assert_eq!(past_eof.content, "");
    }

    #[tokio::test]
    async fn read_truncates_large_output() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("big.txt");
        let line = "x".repeat(100);
        let content = format!("{line}\n").repeat(1000);
        fs::write(&file, content).unwrap();

        let ctx = ToolContext::new(dir.path());
        let tool = ReadTool;

        let out = tool
            .execute(&ctx, json!({ "path": "big.txt" }))
            .await
            .unwrap();
        assert!(out.content.ends_with(TRUNCATION_NOTICE));
        assert!(out.content.len() <= MAX_OUTPUT_BYTES + TRUNCATION_NOTICE.len());
    }

    #[tokio::test]
    async fn read_rejects_unknown_fields() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = ReadTool;

        let err = tool
            .execute(&ctx, json!({ "path": "a.txt", "extra": 1 }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }
}
