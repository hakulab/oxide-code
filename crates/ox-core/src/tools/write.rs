//! Built-in `write` tool for creating or overwriting files.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::message::ToolSpec;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput};

/// Built-in tool that writes content to a file, creating parent directories as needed.
#[derive(Debug, Default, Clone, Copy)]
pub struct WriteTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
}

#[async_trait]
impl Tool for WriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".into(),
            description: "Write content to a file, creating parent directories if needed. Existing files must be read first.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file to write (relative to cwd or absolute)."
                    },
                    "content": {
                        "type": "string",
                        "description": "Full text content to write to the file."
                    }
                },
                "required": ["path", "content"]
            }),
            deferred: false,
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: WriteArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

        if args.path.trim().is_empty() {
            return Err(ToolError::InvalidArgs("path must not be empty".into()));
        }

        let resolved = ctx.resolve_path(&args.path);
        let write_path = if tokio::fs::try_exists(&resolved).await? {
            ctx.file_tracker.check_unchanged(&resolved)?;
            tokio::fs::canonicalize(&resolved).await?
        } else {
            resolved.clone()
        };

        let content_len = args.content.len();
        let content = args.content;
        tokio::task::spawn_blocking(move || crate::fs::atomic_write(&write_path, content))
            .await
            .map_err(|err| ToolError::Io(std::io::Error::other(err)))??;
        ctx.file_tracker.record_read(&resolved)?;

        Ok(ToolOutput::ok(format!(
            "Wrote {content_len} bytes to {}",
            args.path
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn write_creates_parent_dirs_and_records_tracker() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = WriteTool;

        let out = tool
            .execute(
                &ctx,
                json!({ "path": "nested/dir/file.txt", "content": "hello" }),
            )
            .await
            .unwrap();
        assert!(!out.is_error);

        let full_path = dir.path().join("nested/dir/file.txt");
        assert_eq!(fs::read_to_string(&full_path).unwrap(), "hello");
        ctx.file_tracker.check_unchanged(&full_path).unwrap();

        // Subsequent overwrite succeeds because write updated the tracker.
        tool.execute(
            &ctx,
            json!({ "path": "nested/dir/file.txt", "content": "updated" }),
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&full_path).unwrap(), "updated");
    }

    #[tokio::test]
    async fn write_rejects_untracked_existing_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("existing.txt");
        fs::write(&file, "original").unwrap();

        let ctx = ToolContext::new(dir.path());
        let tool = WriteTool;

        let err = tool
            .execute(&ctx, json!({ "path": "existing.txt", "content": "new" }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PreconditionFailed(_)));
    }

    #[tokio::test]
    async fn write_rejects_empty_path() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = WriteTool;

        let err = tool
            .execute(&ctx, json!({ "path": "   ", "content": "new" }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    #[tokio::test]
    async fn write_rejects_unknown_fields() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = WriteTool;

        let err = tool
            .execute(
                &ctx,
                json!({ "path": "a.txt", "content": "new", "extra": true }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }
}
