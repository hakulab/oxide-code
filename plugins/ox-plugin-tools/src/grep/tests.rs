use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use indoc::indoc;
use serde_json::json;
use tempfile::tempdir;

use super::*;
use crate::test_support::{
    assert_path_io_error, assert_path_io_error_case, format_snapshot_matrix, format_tool_error,
    format_tool_output,
};

#[tokio::test]
async fn grep_supports_regex_literal_case_insensitive_and_glob_filter() {
    let dir = tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("src")).expect("mkdir src");
    fs::write(
        dir.path().join("top.rs"),
        indoc! {"
            fn Greeting() {}
            let expr = a + b;
        "},
    )
    .expect("write top.rs");
    fs::write(
        dir.path().join("src/lib.rs"),
        indoc! {"
            fn helper_one() {}
            fn helper_two() {}
        "},
    )
    .expect("write lib.rs");
    fs::write(dir.path().join("notes.md"), "fn helper_doc() {}\n").expect("write notes.md");

    let ctx = ToolContext::new(dir.path());

    let regex_out = execute(
        &ctx,
        json!({ "pattern": "helper_(one|two)", "glob": "*.rs" }),
    )
    .await
    .expect("regex grep");
    assert_eq!(
        regex_out.content,
        "src/lib.rs:1:fn helper_one() {}\nsrc/lib.rs:2:fn helper_two() {}"
    );

    let literal_out = execute(&ctx, json!({ "pattern": "a + b", "literal": true }))
        .await
        .expect("literal grep");
    assert_eq!(literal_out.content, "top.rs:2:let expr = a + b;");

    let ci_out = execute(
        &ctx,
        json!({ "pattern": "greeting", "case_insensitive": true, "glob": "*.rs" }),
    )
    .await
    .expect("case insensitive grep");
    assert_eq!(ci_out.content, "top.rs:1:fn Greeting() {}");
}

#[tokio::test]
async fn grep_skips_binary_and_gitignored_files() {
    let dir = tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join(".git")).expect("mkdir .git");
    fs::write(dir.path().join(".gitignore"), "ignored.txt\n").expect("write .gitignore");
    fs::write(dir.path().join(".git/config"), "needle in git\n").expect("write .git/config");
    fs::write(dir.path().join("ignored.txt"), "needle in ignored\n").expect("write ignored.txt");
    fs::write(dir.path().join("blob.bin"), b"needle\x00binary\n").expect("write blob.bin");
    fs::write(dir.path().join("keep.txt"), "needle in text\n").expect("write keep.txt");

    let ctx = ToolContext::new(dir.path());
    let out = execute(&ctx, json!({ "pattern": "needle" }))
        .await
        .expect("grep");
    assert_eq!(out.content, "keep.txt:1:needle in text");
}

#[tokio::test]
async fn grep_supports_single_file_path_context_files_only_and_limit() {
    let dir = tempdir().expect("tempdir");
    fs::write(
        dir.path().join("a.txt"),
        indoc! {"
            line 1
            match alpha
            line 3
            line 4
            line 5
            match beta
            line 7
        "},
    )
    .expect("write a.txt");
    fs::write(dir.path().join("b.txt"), "match gamma\n").expect("write b.txt");

    let ctx = ToolContext::new(dir.path());

    let single_ctx = execute(
        &ctx,
        json!({ "pattern": "match", "path": "a.txt", "context": 1 }),
    )
    .await
    .expect("single file with context");
    assert_eq!(
        single_ctx.content,
        indoc! {"
            a.txt-1-line 1
            a.txt:2:match alpha
            a.txt-3-line 3
            --
            a.txt-5-line 5
            a.txt:6:match beta
            a.txt-7-line 7"
        }
    );

    let multi_ctx = execute(&ctx, json!({ "pattern": "match", "context": 1 }))
        .await
        .expect("multi-file with context");
    assert_eq!(
        multi_ctx.content,
        indoc! {"
            a.txt-1-line 1
            a.txt:2:match alpha
            a.txt-3-line 3
            --
            a.txt-5-line 5
            a.txt:6:match beta
            a.txt-7-line 7
            --
            b.txt:1:match gamma"
        }
    );

    fs::write(
        dir.path().join("adj.txt"),
        indoc! {"
            before
            match one
            middle
            match two
            after
        "},
    )
    .expect("write adj.txt");
    let overlapping = execute(
        &ctx,
        json!({ "pattern": "match", "path": "adj.txt", "context": 1 }),
    )
    .await
    .expect("overlapping context");
    assert_eq!(
        overlapping.content,
        indoc! {"
            adj.txt-1-before
            adj.txt:2:match one
            adj.txt-3-middle
            adj.txt:4:match two
            adj.txt-5-after"
        }
    );

    let files = execute(&ctx, json!({ "pattern": "match", "files_only": true }))
        .await
        .expect("files_only");
    assert_eq!(files.content, "a.txt\nadj.txt\nb.txt");

    let limited = execute(&ctx, json!({ "pattern": "match", "limit": 2 }))
        .await
        .expect("limited grep");
    assert!(
        limited.content.starts_with(
            "a.txt:2:match alpha\na.txt:6:match beta\n[Output truncated at 2 matches."
        )
    );
}

#[tokio::test]
async fn grep_files_only_truncates_at_limit() {
    let dir = tempdir().expect("tempdir");
    fs::write(dir.path().join("a.txt"), "match alpha\n").expect("write a.txt");
    fs::write(dir.path().join("b.txt"), "match beta\n").expect("write b.txt");
    fs::write(dir.path().join("c.txt"), "match gamma\n").expect("write c.txt");

    let ctx = ToolContext::new(dir.path());
    let out = execute(
        &ctx,
        json!({ "pattern": "match", "files_only": true, "limit": 2 }),
    )
    .await
    .expect("files_only with limit");

    let (body, footer) = out
        .content
        .rsplit_once("\n[Output truncated at ")
        .expect("files_only truncation footer");
    assert_eq!(body.lines().collect::<Vec<_>>(), vec!["a.txt", "b.txt"]);
    assert!(footer.starts_with("2 files."));
}

#[tokio::test]
async fn grep_byte_budget_truncation_drops_incomplete_context_hunk() {
    let dir = tempdir().expect("tempdir");
    let ctx = ToolContext::new(dir.path());
    let body_budget = MAX_OUTPUT_BYTES.saturating_sub(TRUNCATION_FOOTER_RESERVE);

    let cases = [
        ("overflows on hunk separator", 2usize),
        ("overflows on before-context line", 12usize),
        ("overflows on match line after before-context", 130usize),
    ];

    for (label, remaining) in cases {
        let mut content = String::new();
        let mut rendered_len = 0usize;
        let mut line_no = 0usize;
        let chunk = "p".repeat(300);

        loop {
            let next_no = line_no + 1;
            let line = format!("match-{next_no} {chunk}");
            let rendered = format!("ctx.txt:{next_no}:{line}");
            let add = rendered.len() + usize::from(rendered_len > 0);
            if rendered_len + add + remaining + 120 > body_budget {
                break;
            }
            line_no = next_no;
            _ = writeln!(content, "{line}");
            rendered_len += add;
        }

        let pad_no = line_no + 1;
        let after1 = format!("ctx.txt-{}-after-1", pad_no + 1);
        let after2 = format!("ctx.txt-{}-after-2", pad_no + 2);
        let target_len = body_budget - remaining;
        let prefix = format!("ctx.txt:{pad_no}:match-pad ");
        let fixed_tail = 1 + prefix.len() + 1 + after1.len() + 1 + after2.len();
        let pad_needed = target_len - rendered_len - fixed_tail;
        _ = writeln!(content, "match-pad {}", "q".repeat(pad_needed));
        _ = writeln!(content, "after-1");
        _ = writeln!(content, "after-2");
        _ = writeln!(content, "gap");
        _ = writeln!(content, "pre-a {}", "r".repeat(40));
        _ = writeln!(content, "pre-b {}", "r".repeat(40));
        _ = writeln!(content, "match-final {}", "s".repeat(40));

        let file_path = dir.path().join("ctx.txt");
        fs::write(&file_path, &content).expect("write ctx.txt");

        let out = execute(
            &ctx,
            json!({ "pattern": "match-", "path": "ctx.txt", "context": 2, "limit": 500 }),
        )
        .await
        .expect("byte-budget grep");

        let (body, footer) = out
            .content
            .rsplit_once("\n[Output truncated at ")
            .unwrap_or_else(|| panic!("case `{label}`: expected truncation footer"));
        assert!(footer.contains("matches."), "case `{label}`: {footer}");
        let last_line = body
            .lines()
            .last()
            .unwrap_or_else(|| panic!("case `{label}`: non-empty body"));
        assert_eq!(
            last_line, after2,
            "case `{label}`: rollback must drop incomplete hunk back to previous after-context"
        );
    }
}

#[tokio::test]
async fn grep_truncates_overlong_matching_lines_around_match() {
    let dir = tempdir().expect("tempdir");
    let filler = "x".repeat(MAX_LINE_BYTES + 64);
    let long = format!("prefix {filler} needle suffix");
    fs::write(dir.path().join("long.txt"), format!("{long}\n")).expect("write long.txt");

    let ctx = ToolContext::new(dir.path());
    let out = execute(&ctx, json!({ "pattern": "needle" }))
        .await
        .expect("grep long line");
    assert!(out.content.starts_with("long.txt:1:..."));
    assert!(out.content.contains("needle"), "content={}", out.content);
    assert!(out.content.len() < long.len());

    let before_utf8 = "漢".repeat(200);
    let match_utf8 = format!("needle {}", "漢".repeat(200));
    let after_utf8 = "é".repeat(300);
    fs::write(
        dir.path().join("utf8.txt"),
        format!("{before_utf8}\n{match_utf8}\n{after_utf8}\n"),
    )
    .expect("write utf8.txt");

    let utf8_out = execute(
        &ctx,
        json!({ "pattern": "needle", "path": "utf8.txt", "context": 1 }),
    )
    .await
    .expect("grep utf8 context");
    let lines: Vec<&str> = utf8_out.content.lines().collect();
    assert_eq!(lines.len(), 3);
    assert!(lines[0].starts_with("utf8.txt-1-漢"));
    assert!(lines[0].ends_with("..."));
    assert!(lines[0].len() <= "utf8.txt-1-".len() + MAX_LINE_BYTES + "...".len());
    assert!(lines[1].starts_with("utf8.txt:2:needle 漢"));
    assert!(lines[1].ends_with("..."));
    assert!(lines[1].len() <= "utf8.txt:2:".len() + MAX_LINE_BYTES + "...".len());
    assert!(lines[2].starts_with("utf8.txt-3-é"));
    assert!(lines[2].ends_with("..."));
    assert!(lines[2].len() <= "utf8.txt-3-".len() + MAX_LINE_BYTES + "...".len());
}

#[tokio::test]
async fn grep_caps_overlong_line_reads_and_matches_subsequent_lines() {
    let mut raw = Vec::new();
    let overlong_utf8 = format!("{}\nnext line\n", "é".repeat(MAX_READ_LINE_BYTES));
    let mut cursor = Cursor::new(overlong_utf8.into_bytes());

    let first_truncated = read_line_capped(&mut cursor, &mut raw, MAX_READ_LINE_BYTES)
        .expect("capped first line")
        .expect("first line present");
    assert!(first_truncated);
    assert!(raw.len() <= MAX_READ_LINE_BYTES);
    let decoded = decode_line(&raw, true, first_truncated);
    assert!(
        !decoded.contains(char::REPLACEMENT_CHARACTER),
        "truncated UTF-8 boundary should not produce replacement chars"
    );

    let second_truncated = read_line_capped(&mut cursor, &mut raw, MAX_READ_LINE_BYTES)
        .expect("second line")
        .expect("second line present");
    assert!(!second_truncated);
    assert_eq!(decode_line(&raw, false, second_truncated), "next line");

    let dir = tempdir().expect("tempdir");
    let giant_line = format!(
        "prefix needle {}\nsecond line needle\n",
        "x".repeat(MAX_READ_LINE_BYTES * 2)
    );
    fs::write(dir.path().join("giant.log"), giant_line).expect("write giant.log");

    let ctx = ToolContext::new(dir.path());
    let out = execute(&ctx, json!({ "pattern": "needle", "path": "giant.log" }))
        .await
        .expect("grep giant.log");
    let lines: Vec<&str> = out.content.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with("giant.log:1:prefix needle "));
    assert!(lines[0].ends_with("..."));
    assert_eq!(lines[1], "giant.log:2:second line needle");
}

#[tokio::test]
async fn grep_caps_matches_per_file_only_during_directory_walks() {
    let dir = tempdir().expect("tempdir");
    let noisy = (1..=30)
        .map(|i| format!("hit line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(dir.path().join("a_noisy.txt"), format!("{noisy}\n")).expect("write noisy");
    fs::write(dir.path().join("b_other.txt"), "hit in second file\n").expect("write other");

    let ctx = ToolContext::new(dir.path());

    let walk_out = execute(&ctx, json!({ "pattern": "hit" }))
        .await
        .expect("walk grep");
    let noisy_count = walk_out
        .content
        .lines()
        .filter(|line| line.starts_with("a_noisy.txt:"))
        .count();
    assert_eq!(noisy_count, MAX_MATCHES_PER_FILE);
    assert!(
        walk_out
            .content
            .contains("b_other.txt:1:hit in second file")
    );
    assert!(walk_out.content.contains("[Output truncated at "));

    let single_out = execute(&ctx, json!({ "pattern": "hit", "path": "a_noisy.txt" }))
        .await
        .expect("single-file grep");
    assert_eq!(single_out.content.lines().count(), 30);
}

#[tokio::test]
async fn grep_rejects_invalid_args() {
    let dir = tempdir().expect("tempdir");
    let ctx = ToolContext::new(dir.path());

    let cases = [
        ("empty pattern", json!({ "pattern": "" })),
        ("multiline pattern", json!({ "pattern": "foo\nbar" })),
        ("invalid regex", json!({ "pattern": "(unclosed" })),
        ("blank path", json!({ "pattern": "ok", "path": "  " })),
        ("blank glob", json!({ "pattern": "ok", "glob": "  " })),
        (
            "absolute glob",
            json!({ "pattern": "ok", "glob": "/tmp/*.rs" }),
        ),
        ("invalid glob", json!({ "pattern": "ok", "glob": "[bad" })),
        ("zero limit", json!({ "pattern": "ok", "limit": 0 })),
        ("unknown field", json!({ "pattern": "ok", "extra": 1 })),
    ];

    for (label, args) in cases {
        let err = execute(&ctx, args).await.expect_err(label);
        assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
    }
}

#[tokio::test]
async fn grep_missing_path_returns_path_io_error() {
    let dir = tempdir().expect("tempdir");
    let ctx = ToolContext::new(dir.path());

    let err = execute(&ctx, json!({ "pattern": "needle", "path": "missing/dir" }))
        .await
        .expect_err("missing path must fail");

    assert_path_io_error(&err, "missing/dir", io::ErrorKind::NotFound);
}

#[tokio::test]
async fn grep_missing_cwd_returns_dot_path_io_error() {
    let dir = tempdir().expect("tempdir");
    let missing_cwd = dir.path().join("absent");
    let ctx = ToolContext::new(&missing_cwd);

    let cases = [
        ("omitted_path", json!({ "pattern": "needle" })),
        ("dot_path", json!({ "pattern": "needle", "path": "." })),
        (
            "dot_slash_path",
            json!({ "pattern": "needle", "path": "./" }),
        ),
    ];

    for (label, args) in cases {
        let err = execute(&ctx, args).await.expect_err(label);

        assert_path_io_error_case(label, &err, ".", io::ErrorKind::NotFound);
    }
}

#[tokio::test]
async fn grep_unreadable_directory_returns_path_io_error() {
    let dir = tempdir().expect("tempdir");
    let locked = dir.path().join("locked");
    fs::create_dir(&locked).expect("create locked dir");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod 0000");
    let ctx = ToolContext::new(dir.path());

    let result = execute(&ctx, json!({ "pattern": "needle", "path": "locked" })).await;
    // Restore permissions before tempdir cleanup.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("restore permissions");

    let err = result.expect_err("unreadable directory must fail");
    assert_path_io_error(&err, "locked", io::ErrorKind::PermissionDenied);
}

#[test]
fn grep_run_search_missing_single_file_returns_path_io_preserving_base_prefix() {
    let dir = tempdir().expect("tempdir");
    let regex = Regex::new("needle").expect("compile regex");

    let cases = [
        (
            "literal_backslash_prefix",
            r"sub\missing.txt",
            Some(r"sub\missing.txt"),
            r"sub\missing.txt",
        ),
        (
            "relative_prefix",
            "sub/missing.txt",
            Some("sub/missing.txt"),
            "sub/missing.txt",
        ),
        ("fallback_file_name", "missing.txt", None, "missing.txt"),
    ];

    for (label, rel_root, base_prefix, expected_path) in cases {
        let params = SearchParams {
            root: dir.path().join(rel_root),
            base_prefix: base_prefix.map(str::to_owned),
            is_dir: false,
            regex: regex.clone(),
            glob_filter: None,
            context: 0,
            limit: DEFAULT_LIMIT,
            files_only: false,
            include_hidden: true,
            cancel: CancellationToken::new(),
        };

        let Err(err) = run_search(&params) else {
            panic!("case `{label}`: expected error");
        };

        assert_path_io_error_case(label, &err, expected_path, io::ErrorKind::NotFound);
    }
}

#[tokio::test]
async fn grep_contract_snapshot() {
    let dir = tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("src")).expect("mkdir src");
    fs::write(
        dir.path().join("src/lib.rs"),
        indoc! {r#"
            pub fn alpha() -> &'static str {
                let target = "one";
                target
            }

            pub fn beta() -> &'static str {
                let target = "two";
                target
            }
        "#},
    )
    .expect("write src/lib.rs");
    fs::write(
        dir.path().join("src/other.rs"),
        "const OTHER: &str = \"target\";\n",
    )
    .expect("write src/other.rs");

    let ctx = ToolContext::new(dir.path());

    let matches = execute(&ctx, json!({ "pattern": "target" }))
        .await
        .expect("matches");
    let context = execute(
        &ctx,
        json!({ "pattern": "let target", "path": "src/lib.rs", "context": 1 }),
    )
    .await
    .expect("context");
    let files_only = execute(&ctx, json!({ "pattern": "target", "files_only": true }))
        .await
        .expect("files_only");
    let empty = execute(&ctx, json!({ "pattern": "nonexistent_symbol" }))
        .await
        .expect("empty");
    let bad_regex = execute(&ctx, json!({ "pattern": "[unclosed" }))
        .await
        .expect_err("bad regex");

    insta::assert_snapshot!(format_snapshot_matrix([
        ("matches", format_tool_output(&matches)),
        ("context", format_tool_output(&context)),
        ("files_only", format_tool_output(&files_only)),
        ("empty", format_tool_output(&empty)),
        ("bad_regex", format_tool_error(&bad_regex)),
    ]));
}
