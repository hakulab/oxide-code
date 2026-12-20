//! `write` tool for creating or overwriting files atomically.

use ox_protocol::plugin::ToolDefinition;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::display::build_diff_block;
use crate::{
    ToolContext, ToolDisplay, ToolError, ToolOutput, WriteTarget, commit_tracked_write, parse_args,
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
    let mutation = ctx.file_tracker.lock_mutations().await;
    let existed = match tokio::fs::symlink_metadata(&resolved).await {
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };
    let (target, prior_file) = if existed {
        let canonical = ctx
            .file_tracker
            .check_unchanged(ctx.session_id.as_deref(), &resolved)?;
        let prior = match tokio::fs::read_to_string(&canonical).await {
            Ok(text) => PriorFile::Utf8(text),
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => PriorFile::NonUtf8,
            Err(err) => return Err(err.into()),
        };
        (WriteTarget::Existing(canonical), prior)
    } else {
        // Creating parents before the last `..` could add directories outside the approved target.
        if let Some(prefix) = resolved.ancestors().find(|prefix| prefix.ends_with(".."))
            && !tokio::fs::try_exists(prefix).await?
        {
            return Err(ToolError::PreconditionFailed(format!(
                "cannot create missing directories traversed by '..' in '{}'",
                args.path
            )));
        }
        (WriteTarget::New(resolved), PriorFile::New)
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

    commit_tracked_write(ctx, &mutation, target, args.content).await?;

    Ok(ToolOutput::ok(format!("Wrote {content_len} bytes to {}", args.path)).with_display(display))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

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
        ctx.file_tracker
            .record_read(ctx.session_id.as_deref(), &file)
            .expect("record stamp");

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
    async fn concurrent_writes_from_the_same_file_version_only_allow_one_session_to_commit() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("notes");
        fs::write(&file, "original").expect("write original");
        let ctx = ToolContext::new(dir.path());
        let a = ctx.clone().with_session_id("session-a");
        let b = ctx.with_session_id("session-b");
        for reader in [&a, &b] {
            let read = crate::read::execute(reader, json!({ "path": "notes" }))
                .await
                .expect("read original");
            assert_eq!(read.content, "1\toriginal");
        }

        let writes = tokio::join!(
            execute(&a, json!({ "path": "notes", "content": "first" })),
            execute(&b, json!({ "path": "notes", "content": "second" })),
        );

        let (winner, error) = match writes {
            (Ok(_), Err(err)) => ("first", err),
            (Err(err), Ok(_)) => ("second", err),
            other => panic!("expected one successful write, got {other:?}"),
        };
        assert!(matches!(error, ToolError::PreconditionFailed(msg) if msg.contains("modified")));
        assert_eq!(fs::read_to_string(file).expect("read winner"), winner);
    }

    #[tokio::test]
    async fn write_keeps_tilde_literal_and_writes_through_symlink() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());
        let target = dir.path().join("target.txt");
        let link = dir.path().join("~/notes");
        fs::create_dir(dir.path().join("~")).expect("create tilde directory");
        fs::write(&target, "original").expect("write target");
        symlink(&target, &link).expect("create symlink");
        let read = crate::read::execute(&ctx, json!({ "path": "~/notes" }))
            .await
            .expect("read through symlink");
        assert_eq!(read.content, "1\toriginal");

        execute(&ctx, json!({ "path": "~/notes", "content": "updated" }))
            .await
            .expect("write through symlink");

        assert_eq!(fs::read_link(link).expect("read link"), target);
        assert_eq!(fs::read_to_string(target).expect("read target"), "updated");
    }

    #[tokio::test]
    async fn write_and_edit_reject_dangling_final_symlinks_without_replacing_them() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());
        let missing_target = dir.path().join("missing.txt");
        let link = dir.path().join("dangling.txt");
        symlink(&missing_target, &link).expect("create dangling symlink");

        let assert_rejected = |err: ToolError| {
            assert!(
                matches!(
                    err,
                    ToolError::PreconditionFailed(ref msg) if msg.contains("dangling symlink")
                ),
                "{err:?}"
            );
            assert_eq!(fs::read_link(&link).expect("read link"), missing_target);
            assert!(!missing_target.exists());
        };

        let write = execute(&ctx, json!({ "path": "dangling.txt", "content": "new" })).await;
        assert_rejected(write.expect_err("write through dangling symlink"));

        let edit = crate::edit::execute(
            &ctx,
            json!({
                "path": "dangling.txt",
                "edits": [{ "old_text": "old", "new_text": "new" }]
            }),
        )
        .await;
        assert_rejected(edit.expect_err("edit through dangling symlink"));
    }

    #[tokio::test]
    async fn write_through_a_missing_directory_and_parent_keeps_existing_entries() {
        for (label, dangling) in [("unread file", false), ("dangling symlink", true)] {
            let dir = tempdir().expect("tempdir");
            let ctx = ToolContext::new(dir.path());
            let entry = dir.path().join("notes");
            let target = dir.path().join("absent");
            if dangling {
                symlink(&target, &entry).expect("create dangling symlink");
            } else {
                fs::write(&entry, "original").expect("write original");
            }

            let err = execute(
                &ctx,
                json!({ "path": "missing/../notes", "content": "new" }),
            )
            .await
            .expect_err(label);

            assert!(
                matches!(err, ToolError::PreconditionFailed(_)),
                "{label}: {err:?}"
            );
            assert!(!dir.path().join("missing").exists(), "{label}");
            if dangling {
                assert_eq!(fs::read_link(entry).expect("read link"), target);
                assert!(!target.exists());
            } else {
                assert_eq!(fs::read_to_string(entry).expect("read file"), "original");
            }
        }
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
