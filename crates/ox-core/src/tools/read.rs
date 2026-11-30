//! Built-in `read` tool for reading line-numbered file contents.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::message::ToolSpec;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput};

/// Built-in tool that reads a file with 1-indexed line numbers and records the read.
#[derive(Debug, Default, Clone, Copy)]
pub struct ReadTool;

#[derive(Debug, Deserialize)]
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
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: ReadArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

        if args.offset == Some(0) {
            return Err(ToolError::InvalidArgs(
                "offset must be a 1-indexed line number (>= 1)".into(),
            ));
        }
        if args.limit == Some(0) {
            return Err(ToolError::InvalidArgs("limit must be >= 1".into()));
        }

        let resolved = ctx.resolve_path(&args.path);
        let content = tokio::fs::read_to_string(&resolved).await?;
        ctx.file_tracker.record_read(&resolved)?;

        let start_idx = args.offset.unwrap_or(1).saturating_sub(1);
        let lines = content.lines().enumerate().skip(start_idx);
        let formatted: Vec<String> = match args.limit {
            Some(limit) => lines
                .take(limit)
                .map(|(idx, line)| format!("{:>6}\t{line}", idx + 1))
                .collect(),
            None => lines
                .map(|(idx, line)| format!("{:>6}\t{line}", idx + 1))
                .collect(),
        };

        Ok(ToolOutput::ok(formatted.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn read_full_and_sliced_file_records_tracker() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        fs::write(&file, "alpha\nbeta\ngamma\ndelta\n").unwrap();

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
    async fn read_rejects_zero_offset_or_limit() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = ReadTool;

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
}
