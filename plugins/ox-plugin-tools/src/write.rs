//! `write` tool for creating or overwriting files atomically.

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, ToolContext, ToolDisplay, ToolError,
    ToolOutput, lang_from_path, truncate_display_text,
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
}

/// Returns the JSON manifest entry for the `write` tool.
pub fn spec() -> Value {
    json!({
        "name": "write",
        "description": "Write content to a file, creating parent directories if needed. Existing files must be read first.",
        "input_schema": {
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
        },
        "deferred": false,
        "display_arg": "path"
    })
}

/// Atomically writes a file after verifying that any existing target is tracked and unchanged,
/// then records the new metadata stamp in `ctx.file_tracker`.
pub async fn execute(ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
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

    Ok(ToolOutput::ok(format!("Wrote {content_len} bytes to {}", args.path)).with_display(display))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use indoc::indoc;
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::test_support::{format_snapshot_matrix, format_tool_output};

    #[tokio::test]
    async fn write_creates_parent_dirs_and_records_tracker() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let out = execute(
            &ctx,
            json!({ "path": "nested/dir/file.txt", "content": "hello" }),
        )
        .await
        .expect("write new file");
        assert!(!out.is_error);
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
        assert_eq!(fs::read_to_string(&full_path).expect("read"), "hello");
        ctx.file_tracker
            .check_unchanged(&full_path)
            .expect("tracked");

        let updated = execute(
            &ctx,
            json!({ "path": "nested/dir/file.txt", "content": "updated" }),
        )
        .await
        .expect("overwrite tracked file");
        assert_eq!(fs::read_to_string(&full_path).expect("read"), "updated");
        assert_eq!(
            updated.display.expect("updated display").preview.as_deref(),
            Some("updated 1 line (7 B)")
        );

        let empty = execute(
            &ctx,
            json!({ "path": "nested/dir/empty.rs", "content": "" }),
        )
        .await
        .expect("write empty");
        let empty_display = empty.display.expect("empty display");
        assert_eq!(
            empty_display.preview.as_deref(),
            Some("created 0 lines (0 B)")
        );
        assert_eq!(empty_display.blocks, []);
    }

    #[tokio::test]
    async fn write_rejects_untracked_existing_file_and_invalid_args() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("existing.txt");
        fs::write(&file, "original").expect("write original");

        let ctx = ToolContext::new(dir.path());
        let err = execute(&ctx, json!({ "path": "existing.txt", "content": "new" }))
            .await
            .expect_err("untracked overwrite rejected");
        assert!(matches!(err, ToolError::PreconditionFailed(_)));

        let cases = [
            ("blank path", json!({ "path": "   ", "content": "new" })),
            (
                "unknown field",
                json!({ "path": "a.txt", "content": "new", "extra": true }),
            ),
        ];
        for (label, args) in cases {
            let err = execute(&ctx, args).await.expect_err(label);
            assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
        }
    }

    #[tokio::test]
    async fn write_contract_snapshot() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let created = execute(
            &ctx,
            json!({
                "path": "nested/app.rs",
                "content": indoc! {"
                    fn main() {
                        println!(\"v1\");
                    }
                "}
            }),
        )
        .await
        .expect("create file");

        let overwritten = execute(
            &ctx,
            json!({
                "path": "nested/app.rs",
                "content": indoc! {"
                    fn main() {
                        let version = \"v2\";
                        println!(\"{version}\");
                    }
                "}
            }),
        )
        .await
        .expect("overwrite file");

        let empty = execute(
            &ctx,
            json!({
                "path": "nested/empty.txt",
                "content": ""
            }),
        )
        .await
        .expect("create empty file");

        insta::assert_snapshot!(format_snapshot_matrix([
            ("create", format_tool_output(&created)),
            ("overwrite", format_tool_output(&overwritten)),
            ("create_empty", format_tool_output(&empty)),
        ]));
    }
}
