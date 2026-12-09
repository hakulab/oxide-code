//! Built-in `write` tool for creating or overwriting files.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::message::ToolSpec;
use crate::tools::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, Tool, ToolContext, ToolDisplay, ToolError,
    ToolOutput, lang_from_path, truncate_display_text,
};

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
            display_arg: Some("path".into()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: WriteArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

        if args.path.trim().is_empty() {
            return Err(ToolError::InvalidArgs("path must not be empty".into()));
        }

        let resolved = ctx.resolve_path(&args.path);
        let existed = tokio::fs::try_exists(&resolved).await?;
        let write_path = if existed {
            ctx.file_tracker.check_unchanged(&resolved)?;
            tokio::fs::canonicalize(&resolved).await?
        } else {
            resolved.clone()
        };

        let content_len = args.content.len();
        let line_count = args.content.lines().count();
        let verb = if existed { "updated" } else { "created" };
        let line_word = if line_count == 1 { "line" } else { "lines" };
        let mut display = ToolDisplay::default()
            .with_summary(args.path.clone())
            .with_preview(format!("{verb} {line_count} {line_word} ({content_len} B)"));
        if !args.content.is_empty() {
            let (snippet, truncated) =
                truncate_display_text(&args.content, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
            display = display.with_block(DisplayBlock::Code {
                lang: lang_from_path(&args.path),
                title: None,
                start_line: Some(1),
                content: snippet,
                truncated,
            });
        }

        let content = args.content;
        tokio::task::spawn_blocking(move || crate::fs::atomic_write(&write_path, content))
            .await
            .map_err(|err| ToolError::Io(std::io::Error::other(err)))??;
        ctx.file_tracker.record_read(&resolved)?;

        Ok(
            ToolOutput::ok(format!("Wrote {content_len} bytes to {}", args.path))
                .with_display(display),
        )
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
        assert_eq!(tool.spec().display_arg.as_deref(), Some("path"));
        let created_display = out.display.expect("write should set display");
        assert_eq!(
            created_display.summary.as_deref(),
            Some("nested/dir/file.txt")
        );
        assert_eq!(
            created_display.preview.as_deref(),
            Some("created 1 line (5 B)")
        );
        assert_eq!(
            created_display.blocks,
            vec![DisplayBlock::Code {
                lang: Some("txt".into()),
                title: None,
                start_line: Some(1),
                content: "hello".into(),
                truncated: false,
            }]
        );

        let full_path = dir.path().join("nested/dir/file.txt");
        assert_eq!(fs::read_to_string(&full_path).unwrap(), "hello");
        ctx.file_tracker.check_unchanged(&full_path).unwrap();

        // Subsequent overwrite succeeds because write updated the tracker.
        let updated = tool
            .execute(
                &ctx,
                json!({ "path": "nested/dir/file.txt", "content": "updated" }),
            )
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(&full_path).unwrap(), "updated");
        assert_eq!(
            updated.display.unwrap().preview.as_deref(),
            Some("updated 1 line (7 B)")
        );

        // Empty write omits the Code block.
        let empty = tool
            .execute(
                &ctx,
                json!({ "path": "nested/dir/empty.rs", "content": "" }),
            )
            .await
            .unwrap();
        let empty_display = empty.display.expect("empty write should set display");
        assert_eq!(
            empty_display.preview.as_deref(),
            Some("created 0 lines (0 B)")
        );
        assert_eq!(empty_display.blocks, []);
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
    async fn write_rejects_invalid_args() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = WriteTool;

        let cases = [
            ("blank path", json!({ "path": "   ", "content": "new" })),
            (
                "unknown field",
                json!({ "path": "a.txt", "content": "new", "extra": true }),
            ),
        ];
        for (label, args) in cases {
            let err = tool.execute(&ctx, args).await.expect_err(label);
            assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
        }
    }
}
