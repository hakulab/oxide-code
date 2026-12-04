//! Built-in `edit` tool for targeted text replacement in files.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::message::ToolSpec;
use crate::tools::{Tool, ToolContext, ToolError, ToolOutput};

/// Built-in tool that replaces exact text in a previously read file.
#[derive(Debug, Default, Clone, Copy)]
pub struct EditTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    old_text: String,
    new_text: String,
    #[serde(default)]
    replace_all: bool,
}

#[async_trait]
impl Tool for EditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description:
                "Replace exact text in a file. The file must have been read and unchanged on disk."
                    .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file to edit (relative to cwd or absolute)."
                    },
                    "old_text": {
                        "type": "string",
                        "description": "Exact substring to find and replace."
                    },
                    "new_text": {
                        "type": "string",
                        "description": "Replacement text."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "description": "When true, replace every occurrence instead of requiring a unique match."
                    }
                },
                "required": ["path", "old_text", "new_text"]
            }),
            deferred: false,
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: EditArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

        if args.path.trim().is_empty() {
            return Err(ToolError::InvalidArgs("path must not be empty".into()));
        }
        if args.old_text.is_empty() {
            return Err(ToolError::InvalidArgs("old_text must not be empty".into()));
        }

        let resolved = ctx.resolve_path(&args.path);
        ctx.file_tracker.check_unchanged(&resolved)?;

        let content = tokio::fs::read_to_string(&resolved).await?;
        let count = content.matches(&args.old_text).count();
        if count == 0 {
            return Err(ToolError::PreconditionFailed(format!(
                "old_text not found in '{}'",
                args.path
            )));
        }
        if count > 1 && !args.replace_all {
            return Err(ToolError::PreconditionFailed(format!(
                "old_text matched {count} times in '{}'. Provide more context or set replace_all to true",
                args.path
            )));
        }

        let updated = content.replace(&args.old_text, &args.new_text);

        let write_path = tokio::fs::canonicalize(&resolved).await?;
        tokio::task::spawn_blocking(move || crate::fs::atomic_write(&write_path, updated))
            .await
            .map_err(|err| ToolError::Io(std::io::Error::other(err)))??;
        ctx.file_tracker.record_read(&resolved)?;

        Ok(ToolOutput::ok(format!(
            "Replaced {count} occurrence(s) in {}",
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
    use crate::tools::ReadTool;

    #[tokio::test]
    async fn edit_requires_read_and_detects_drift() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("code.rs");
        fs::write(&file, "let x = 1;\n").unwrap();

        let ctx = ToolContext::new(dir.path());
        let edit = EditTool;
        let read = ReadTool;

        // Fails before read.
        let err = edit
            .execute(
                &ctx,
                json!({ "path": "code.rs", "old_text": "1", "new_text": "2" }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PreconditionFailed(_)));

        // Read then external modification -> drift detected.
        read.execute(&ctx, json!({ "path": "code.rs" }))
            .await
            .unwrap();
        fs::write(&file, "let x = 100;\n").unwrap();

        let err = edit
            .execute(
                &ctx,
                json!({ "path": "code.rs", "old_text": "100", "new_text": "200" }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("modified")));
    }

    #[tokio::test]
    async fn edit_unique_ambiguous_missing_and_replace_all() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("items.txt");
        fs::write(&file, "foo bar foo\n").unwrap();

        let ctx = ToolContext::new(dir.path());
        ReadTool
            .execute(&ctx, json!({ "path": "items.txt" }))
            .await
            .unwrap();

        let edit = EditTool;

        // Missing text.
        let err = edit
            .execute(
                &ctx,
                json!({ "path": "items.txt", "old_text": "baz", "new_text": "qux" }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("not found")));

        // Ambiguous without replace_all.
        let err = edit
            .execute(
                &ctx,
                json!({ "path": "items.txt", "old_text": "foo", "new_text": "baz" }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("matched 2 times"))
        );

        // Unique replacement succeeds and updates tracker.
        edit.execute(
            &ctx,
            json!({ "path": "items.txt", "old_text": "bar", "new_text": "mid" }),
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "foo mid foo\n");

        // replace_all replaces all remaining occurrences.
        edit.execute(
            &ctx,
            json!({ "path": "items.txt", "old_text": "foo", "new_text": "end", "replace_all": true }),
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "end mid end\n");
    }

    #[tokio::test]
    async fn edit_rejects_empty_path_or_old_text() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let edit = EditTool;

        let err = edit
            .execute(
                &ctx,
                json!({ "path": "", "old_text": "a", "new_text": "b" }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));

        let err = edit
            .execute(
                &ctx,
                json!({ "path": "items.txt", "old_text": "", "new_text": "b" }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    #[tokio::test]
    async fn edit_rejects_unknown_fields() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let edit = EditTool;

        let err = edit
            .execute(
                &ctx,
                json!({
                    "path": "items.txt",
                    "old_text": "a",
                    "new_text": "b",
                    "extra": 1,
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn edit_preserves_symlink_and_updates_target() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("real.txt");
        let link = dir.path().join("link.txt");
        fs::write(&target, "hello world\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let ctx = ToolContext::new(dir.path());
        ReadTool
            .execute(&ctx, json!({ "path": "link.txt" }))
            .await
            .unwrap();

        EditTool
            .execute(
                &ctx,
                json!({ "path": "link.txt", "old_text": "world", "new_text": "oxide" }),
            )
            .await
            .unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "hello oxide\n");
    }
}
