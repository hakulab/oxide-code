//! `write` tool for creating or overwriting files atomically.

use ox_protocol::plugin::ToolDefinition;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::display::build_diff_block;
use crate::{
    ToolContext, ToolDisplay, ToolError, ToolOutput, commit_tracked_write, parse_args,
    resolve_non_empty_path,
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
}

/// Returns the manifest definition for the `write` tool.
pub(crate) fn spec() -> ToolDefinition {
    ToolDefinition {
        name: "write".to_owned(),
        description: "Write content to a file, creating parent directories if needed. Overwriting a file requires a prior read or write of its current version.".to_owned(),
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
            "required": ["path", "content"],
            "additionalProperties": false
        }),
        deferred: false,
        read_only: false,
        display_arg: Some("path".to_owned()),
    }
}

enum PriorFile {
    New,
    Utf8(String),
    NonUtf8,
}

/// Atomically writes a file after verifying that any existing target is tracked and unchanged,
/// then records the new metadata stamp in `ctx.file_tracker`.
pub(crate) async fn execute(ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
    let args: WriteArgs = parse_args(args)?;

    let resolved = resolve_non_empty_path(ctx, &args.path)?;
    let existed = tokio::fs::try_exists(&resolved).await?;
    let (write_path, prior_file) = if existed {
        ctx.file_tracker.check_unchanged(&resolved)?;
        let prior = match tokio::fs::read_to_string(&resolved).await {
            Ok(text) => PriorFile::Utf8(text),
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => PriorFile::NonUtf8,
            Err(err) => return Err(err.into()),
        };
        let canonical = tokio::fs::canonicalize(&resolved).await?;
        (canonical, prior)
    } else {
        (resolved.clone(), PriorFile::New)
    };

    let content_len = args.content.len();
    let line_count = args.content.lines().count();
    let verb = if existed { "updated" } else { "created" };
    let line_word = if line_count == 1 { "line" } else { "lines" };
    let mut display = ToolDisplay::default()
        .with_summary(args.path.clone())
        .with_preview(format!("{verb} {line_count} {line_word} ({content_len} B)"));
    match prior_file {
        PriorFile::New => {
            let (diff_block, _, _) = build_diff_block(&args.path, None, &args.content);
            display = display.with_block(diff_block);
        }
        PriorFile::Utf8(prior) => {
            let (diff_block, _, _) = build_diff_block(&args.path, Some(&prior), &args.content);
            display = display.with_block(diff_block);
        }
        PriorFile::NonUtf8 => {}
    }

    commit_tracked_write(ctx, &resolved, write_path, args.content).await?;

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

        let created = execute(
            &ctx,
            json!({ "path": "nested/dir/file.txt", "content": "hello" }),
        )
        .await
        .expect("write new file");

        assert!(matches!(
            created.display.as_ref().and_then(|d| d.blocks.first()),
            Some(crate::DisplayBlock::Diff {
                start_line: Some(1),
                old_text: None,
                new_text: Some(new),
                ..
            }) if new == "hello"
        ));

        let full_path = dir.path().join("nested/dir/file.txt");
        assert_eq!(fs::read_to_string(&full_path).expect("read"), "hello");
        ctx.file_tracker
            .check_unchanged(&full_path)
            .expect("tracked");

        let overwritten = execute(
            &ctx,
            json!({ "path": "nested/dir/file.txt", "content": "updated" }),
        )
        .await
        .expect("overwrite tracked file");
        assert!(matches!(
            overwritten.display.as_ref().and_then(|d| d.blocks.first()),
            Some(crate::DisplayBlock::Diff {
                start_line: Some(1),
                old_text: Some(old),
                new_text: Some(new),
                ..
            }) if old == "hello" && new == "updated"
        ));
        assert_eq!(fs::read_to_string(&full_path).expect("read"), "updated");
    }

    #[tokio::test]
    async fn write_overwrites_tracked_non_utf8_file_without_diff_block() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("binary.dat");
        fs::write(&file, [0xff, 0xfe, 0x00, 0x80]).expect("write invalid utf-8");

        let ctx = ToolContext::new(dir.path());
        ctx.file_tracker.record_read(&file).expect("record stamp");

        let output = execute(
            &ctx,
            json!({ "path": "binary.dat", "content": "plain text" }),
        )
        .await
        .expect("overwrite non-utf8 file");
        assert_eq!(fs::read_to_string(&file).expect("read"), "plain text");
        assert!(
            output
                .display
                .as_ref()
                .is_some_and(|display| display.blocks.is_empty()),
            "non-UTF-8 overwrite must omit diff block instead of treating file as newly created"
        );
    }

    #[tokio::test]
    async fn write_rejects_untracked_existing_file() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("existing.txt");
        fs::write(&file, "original").expect("write original");

        let ctx = ToolContext::new(dir.path());
        let err = execute(&ctx, json!({ "path": "existing.txt", "content": "new" }))
            .await
            .expect_err("untracked overwrite rejected");
        assert!(matches!(err, ToolError::PreconditionFailed(_)));
    }

    #[tokio::test]
    async fn write_rejects_invalid_args() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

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
                "content": indoc! {r#"
                    fn main() {
                        println!("v1");
                    }
                "#}
            }),
        )
        .await
        .expect("create file");

        let overwritten = execute(
            &ctx,
            json!({
                "path": "nested/app.rs",
                "content": indoc! {r#"
                    fn main() {
                        let version = "v2";
                        println!("{version}");
                    }
                "#}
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
