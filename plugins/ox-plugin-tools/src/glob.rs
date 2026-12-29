//! `glob` tool for finding files matching a glob pattern while respecting `.gitignore` and
//! `.ignore` rules.

use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::sync::Arc;

use globset::GlobMatcher;
use ox_protocol::plugin::ToolDefinition;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::display::clamped_text_block;
use crate::{
    MAX_OUTPUT_BYTES, SandboxRuntime, TRUNCATION_FOOTER_RESERVE, ToolContext, ToolDisplay,
    ToolError, ToolOutput, build_file_walker, compile_glob_pattern, format_relative_display_path,
    format_search_summary, parse_args, resolve_optional_path,
};

const DEFAULT_LIMIT: usize = 200;
const MAX_LIMIT: usize = 1000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    pattern: String,
    path: Option<String>,
    limit: Option<usize>,
    include_hidden: Option<bool>,
}

/// Returns the manifest definition for the `glob` tool.
pub(crate) fn spec() -> ToolDefinition {
    ToolDefinition {
        name: "glob".to_owned(),
        description: "Find files matching a glob pattern under a directory, respecting .gitignore and .ignore rules.".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": r#"Relative glob pattern to match file paths (bare patterns such as "*.rs" match recursively)."#
                },
                "path": {
                    "type": "string",
                    "description": r#"Optional directory to search (relative to cwd or absolute, defaults to ".")."#
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional maximum number of matching paths to return (defaults to 200, capped at 1000)."
                },
                "include_hidden": {
                    "type": "boolean",
                    "description": "When true, include hidden files and directories (still skips VCS directories such as .git). Defaults to true."
                }
            },
            "required": ["pattern"],
            "additionalProperties": false
        }),
        deferred: false,
        read_only: true,
        parallel_safe: true,
        backgroundable: false,
        subagent_only: false,
        display_arg: Some("pattern".to_owned()),
    }
}

/// Executes the `glob` tool with the given context and JSON arguments.
pub(crate) async fn execute(ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
    let args: GlobArgs = parse_args(args)?;

    if args.limit == Some(0) {
        return Err(ToolError::InvalidArgs("limit must be >= 1".into()));
    }

    let (search_root, base_prefix) = resolve_optional_path(ctx, args.path.as_deref())?;
    let matcher = compile_glob_pattern(&args.pattern, "pattern")?;

    let display_root = base_prefix.as_deref().unwrap_or(".");
    ctx.check_read(&search_root, display_root)?;
    let meta = tokio::fs::metadata(&search_root)
        .await
        .map_err(|err| ToolError::path_io(display_root, err))?;
    if !meta.is_dir() {
        return Err(ToolError::InvalidArgs(format!(
            "path is not a directory: {display_root}"
        )));
    }
    let canonical_root = tokio::fs::canonicalize(&search_root)
        .await
        .map_err(|err| ToolError::path_io(display_root, err))?;
    ctx.check_read(&canonical_root, display_root)?;
    _ = tokio::fs::read_dir(&canonical_root)
        .await
        .map_err(|err| ToolError::path_io(display_root, err))?;

    let limit = args.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
    let include_hidden = args.include_hidden.unwrap_or(true);
    let cancel = ctx.cancel.clone();
    let sandbox = ctx.sandbox.clone();
    let walk_prefix = base_prefix.clone();

    let result = tokio::task::spawn_blocking(move || {
        walk_glob(
            &canonical_root,
            walk_prefix.as_deref(),
            &matcher,
            limit,
            include_hidden,
            sandbox,
            &cancel,
        )
    })
    .await
    .map_err(|err| ToolError::Io(io::Error::other(err)))?;

    Ok(build_glob_output(
        &args.pattern,
        base_prefix.as_deref(),
        &result,
    ))
}

struct GlobResult {
    body: String,
    count: usize,
    truncated: bool,
}

fn walk_glob(
    root: &Path,
    base_prefix: Option<&str>,
    matcher: &GlobMatcher,
    limit: usize,
    include_hidden: bool,
    sandbox: Option<Arc<SandboxRuntime>>,
    cancel: &CancellationToken,
) -> GlobResult {
    let body_budget = MAX_OUTPUT_BYTES.saturating_sub(TRUNCATION_FOOTER_RESERVE);
    let mut body = String::new();
    let mut count = 0usize;
    let mut truncated = false;

    let walker = build_file_walker(root, include_hidden, sandbox).build();
    for entry in walker {
        if cancel.is_cancelled() {
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(root) else {
            continue;
        };
        if !matcher.is_match(rel) {
            continue;
        }

        if count >= limit {
            truncated = true;
            break;
        }

        let formatted = format_relative_display_path(base_prefix, rel);
        let separator_len = usize::from(!body.is_empty());
        if !body.is_empty() && body.len() + separator_len + formatted.len() > body_budget {
            truncated = true;
            break;
        }

        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&formatted);
        count += 1;
    }

    GlobResult {
        body,
        count,
        truncated,
    }
}

fn build_glob_output(pattern: &str, path: Option<&str>, result: &GlobResult) -> ToolOutput {
    let mut display = ToolDisplay::default();
    if let Some(summary) = format_search_summary(pattern, path) {
        display = display.with_summary(summary);
    }

    if result.count == 0 {
        return ToolOutput::ok("No files matched.").with_display(display.with_preview("0 files"));
    }

    let count = result.count;
    let file_word = if count == 1 { "file" } else { "files" };
    let preview = if result.truncated {
        format!("{count}+ files")
    } else {
        format!("{count} {file_word}")
    };

    let mut content = result.body.clone();
    if result.truncated {
        _ = write!(
            content,
            "\n[Output truncated at {count} {file_word}. Narrow pattern or path to see more.]"
        );
    }

    let display = display.with_preview(preview).with_block(clamped_text_block(
        None,
        &result.body,
        false,
        result.truncated,
    ));

    ToolOutput::ok(content).with_display(display)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use indoc::indoc;
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::test_support::{
        UnreadableDirGuard, assert_path_io_error, assert_path_io_error_case,
        format_snapshot_matrix, format_tool_output,
    };

    #[tokio::test]
    async fn glob_respects_gitignore_vcs_and_hidden_settings() {
        let dir = tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join(".git/objects")).expect("mkdir .git");
        fs::create_dir_all(dir.path().join(".jj/repo")).expect("mkdir .jj");
        fs::create_dir_all(dir.path().join(".hidden")).expect("mkdir .hidden");
        fs::create_dir_all(dir.path().join("src")).expect("mkdir src");
        fs::create_dir_all(dir.path().join("ignored_dir")).expect("mkdir ignored_dir");
        fs::write(
            dir.path().join(".gitignore"),
            indoc! {"
                ignored_dir/
                *.log
            "},
        )
        .expect("write .gitignore");
        fs::write(dir.path().join(".ignore"), "skip.txt\n").expect("write .ignore");
        fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
        fs::write(dir.path().join(".jj/repo/store"), "jj\n").expect("write jj store");
        fs::write(dir.path().join(".env"), "KEY=val\n").expect("write .env");
        fs::write(dir.path().join(".hidden/note.txt"), "secret\n").expect("write hidden note");
        fs::write(dir.path().join("src/lib.rs"), "pub fn a() {}\n").expect("write lib.rs");
        fs::write(dir.path().join("ignored_dir/drop.rs"), "ignored\n").expect("write drop.rs");
        fs::write(dir.path().join("debug.log"), "log\n").expect("write debug.log");
        fs::write(dir.path().join("skip.txt"), "skip\n").expect("write skip.txt");

        let ctx = ToolContext::new(dir.path());

        let default_out = execute(&ctx, json!({ "pattern": "**/*" }))
            .await
            .expect("default glob");
        let lines: Vec<&str> = default_out.content.lines().collect();
        assert!(lines.contains(&".env"), "lines={lines:?}");
        assert!(lines.contains(&".hidden/note.txt"), "lines={lines:?}");
        assert!(lines.contains(&"src/lib.rs"), "lines={lines:?}");
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with(".git/") || line.starts_with(".jj/")),
            "must skip VCS dirs: {lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("ignored_dir")),
            "must respect .gitignore: {lines:?}"
        );
        assert!(
            !lines.contains(&"debug.log") && !lines.contains(&"skip.txt"),
            "must respect .gitignore and .ignore: {lines:?}"
        );

        let no_hidden = execute(&ctx, json!({ "pattern": "**/*", "include_hidden": false }))
            .await
            .expect("no-hidden glob");
        assert_eq!(no_hidden.content, "src/lib.rs");

        let bare = execute(&ctx, json!({ "pattern": "./*.rs" }))
            .await
            .expect("bare pattern with ./");
        assert_eq!(bare.content, "src/lib.rs");
    }

    #[tokio::test]
    async fn glob_truncates_at_limit() {
        let dir = tempdir().expect("tempdir");
        for name in ["a.rs", "b.rs", "c.rs", "d.rs"] {
            fs::write(dir.path().join(name), "").expect("write file");
        }

        let ctx = ToolContext::new(dir.path());
        let limited = execute(&ctx, json!({ "pattern": "*.rs", "limit": 2 }))
            .await
            .expect("limited glob");

        assert!(
            limited
                .content
                .starts_with("a.rs\nb.rs\n[Output truncated at 2 files.")
        );
        assert_eq!(
            limited.display.as_ref().and_then(|d| d.preview.as_deref()),
            Some("2+ files")
        );

        let exact = execute(&ctx, json!({ "pattern": "*.rs", "limit": 4 }))
            .await
            .expect("exact glob");
        assert_eq!(exact.content, "a.rs\nb.rs\nc.rs\nd.rs");
        assert_eq!(
            exact.display.as_ref().and_then(|d| d.preview.as_deref()),
            Some("4 files")
        );
    }

    #[tokio::test]
    async fn glob_rejects_invalid_args() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("not_a_dir.txt");
        fs::write(&file, "hi").expect("write file");
        let ctx = ToolContext::new(dir.path());

        let cases = [
            ("blank pattern", json!({ "pattern": "   " })),
            ("dot-slash only", json!({ "pattern": "./" })),
            ("absolute pattern", json!({ "pattern": "/etc/*.conf" })),
            ("invalid glob", json!({ "pattern": "[unclosed" })),
            ("blank path", json!({ "pattern": "*.rs", "path": " " })),
            ("zero limit", json!({ "pattern": "*.rs", "limit": 0 })),
            (
                "path is a file",
                json!({ "pattern": "*.rs", "path": "not_a_dir.txt" }),
            ),
            ("unknown field", json!({ "pattern": "*.rs", "extra": true })),
        ];

        for (label, args) in cases {
            let err = execute(&ctx, args).await.expect_err(label);
            assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
        }
    }

    #[tokio::test]
    async fn glob_missing_path_returns_path_io_error() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let err = execute(&ctx, json!({ "pattern": "*.rs", "path": "missing/dir" }))
            .await
            .expect_err("missing path must fail");

        assert_path_io_error(&err, "missing/dir", io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn glob_missing_cwd_returns_dot_path_io_error() {
        let dir = tempdir().expect("tempdir");
        let missing_cwd = dir.path().join("absent");
        let ctx = ToolContext::new(&missing_cwd);

        let cases = [
            ("omitted_path", json!({ "pattern": "*.rs" })),
            ("dot_path", json!({ "pattern": "*.rs", "path": "." })),
            ("dot_slash_path", json!({ "pattern": "*.rs", "path": "./" })),
        ];

        for (label, args) in cases {
            let err = execute(&ctx, args).await.expect_err(label);

            assert_path_io_error_case(label, &err, ".", io::ErrorKind::NotFound);
        }
    }

    #[tokio::test]
    async fn glob_unreadable_directory_returns_path_io_error() {
        let dir = tempdir().expect("tempdir");
        let Some(_locked) = UnreadableDirGuard::create(dir.path().join("locked")) else {
            return;
        };
        let ctx = ToolContext::new(dir.path());

        let err = execute(&ctx, json!({ "pattern": "*.rs", "path": "locked" }))
            .await
            .expect_err("unreadable directory must fail");

        assert_path_io_error(&err, "locked", io::ErrorKind::PermissionDenied);
    }

    #[tokio::test]
    async fn glob_contract_snapshot() {
        let dir = tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("src/nested")).expect("mkdir src/nested");
        fs::write(dir.path().join("Cargo.toml"), "[package]\n").expect("write Cargo.toml");
        fs::write(dir.path().join("src/lib.rs"), "").expect("write lib.rs");
        fs::write(dir.path().join("src/main.rs"), "").expect("write main.rs");
        fs::write(dir.path().join("src/nested/mod.rs"), "").expect("write mod.rs");

        let ctx = ToolContext::new(dir.path());

        let recursive = execute(&ctx, json!({ "pattern": "**/*.rs" }))
            .await
            .expect("recursive glob");
        let scoped = execute(&ctx, json!({ "pattern": "*.rs", "path": "src" }))
            .await
            .expect("scoped glob");
        let truncated = execute(&ctx, json!({ "pattern": "**/*.rs", "limit": 2 }))
            .await
            .expect("truncated glob");
        let empty = execute(&ctx, json!({ "pattern": "**/*.py" }))
            .await
            .expect("empty glob");

        insta::assert_snapshot!(format_snapshot_matrix([
            ("recursive", format_tool_output(&recursive)),
            ("scoped", format_tool_output(&scoped)),
            ("truncated", format_tool_output(&truncated)),
            ("empty", format_tool_output(&empty)),
        ]));
    }
}
