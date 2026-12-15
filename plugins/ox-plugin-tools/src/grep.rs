//! `grep` tool for searching file contents with regular expressions or literal strings while
//! respecting `.gitignore` and `.ignore` rules.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Cursor, Read as _};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::display::clamped_text_block;
use crate::{
    MAX_OUTPUT_BYTES, ToolContext, ToolDisplay, ToolError, ToolOutput, build_file_walker,
    format_relative_display_path, format_search_summary, resolve_optional_path,
};

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;
const MAX_CONTEXT: usize = 10;
const MAX_LINE_BYTES: usize = 512;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
const TRUNCATION_FOOTER_RESERVE: usize = 128;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    #[serde(default)]
    case_insensitive: bool,
    #[serde(default)]
    literal: bool,
    context: Option<usize>,
    limit: Option<usize>,
    #[serde(default)]
    files_only: bool,
}

/// Returns the JSON manifest entry for the `grep` tool.
pub(crate) fn spec() -> Value {
    json!({
        "name": "grep",
        "description": "Search file contents for a regular expression or literal string, respecting .gitignore and .ignore rules.",
        "input_schema": {
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Regular expression pattern to search for (or literal string when literal is true)."
                },
                "path": {
                    "type": "string",
                    "description": "Optional file or directory to search (relative to cwd or absolute, defaults to \".\")."
                },
                "glob": {
                    "type": "string",
                    "description": "Optional glob pattern to filter searched files (for example, \"*.rs\" or \"src/**/*.toml\")."
                },
                "case_insensitive": {
                    "type": "boolean",
                    "description": "When true, match case-insensitively. Defaults to false."
                },
                "literal": {
                    "type": "boolean",
                    "description": "When true, treat pattern as a fixed literal string. Defaults to false."
                },
                "context": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 10,
                    "description": "Optional number of context lines before and after each match (defaults to 0, capped at 10)."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional maximum number of matching lines (or files when files_only is true) to return (defaults to 100, capped at 500)."
                },
                "files_only": {
                    "type": "boolean",
                    "description": "When true, return only matching file paths. Defaults to false."
                }
            },
            "required": ["pattern"],
            "additionalProperties": false
        },
        "deferred": false,
        "read_only": true,
        "display_arg": "pattern"
    })
}

/// Executes the `grep` tool with the given context and JSON arguments.
pub(crate) async fn execute(ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
    let args: GrepArgs =
        serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

    if args.pattern.is_empty() {
        return Err(ToolError::InvalidArgs("pattern must not be empty".into()));
    }
    if args.limit == Some(0) {
        return Err(ToolError::InvalidArgs("limit must be >= 1".into()));
    }

    let (search_root, base_prefix) = resolve_optional_path(ctx, args.path.as_deref())?;
    let regex_source = if args.literal {
        regex::escape(&args.pattern)
    } else {
        args.pattern.clone()
    };
    let regex = RegexBuilder::new(&regex_source)
        .case_insensitive(args.case_insensitive)
        .build()
        .map_err(|err| ToolError::InvalidArgs(format!("invalid regex pattern: {err}")))?;

    let glob_filter = match args.glob.as_deref() {
        Some(pattern) => Some(compile_glob_filter(pattern)?),
        None => None,
    };

    let meta = tokio::fs::metadata(&search_root).await?;
    let is_dir = meta.is_dir();

    let params = SearchParams {
        root: search_root,
        base_prefix: base_prefix.clone(),
        is_dir,
        regex,
        glob_filter,
        context: args.context.unwrap_or(0).min(MAX_CONTEXT),
        limit: args.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT),
        files_only: args.files_only,
        cancel: ctx.cancel.clone(),
    };

    let result = tokio::task::spawn_blocking(move || run_search(&params))
        .await
        .map_err(|err| ToolError::Io(io::Error::other(err)))??;

    Ok(build_grep_output(
        &args.pattern,
        base_prefix.as_deref(),
        args.files_only,
        &result,
    ))
}

struct SearchParams {
    root: PathBuf,
    base_prefix: Option<String>,
    is_dir: bool,
    regex: Regex,
    glob_filter: Option<GlobMatcher>,
    context: usize,
    limit: usize,
    files_only: bool,
    cancel: CancellationToken,
}

struct SearchState {
    body: String,
    body_budget: usize,
    matched_lines: usize,
    matched_files: usize,
    truncated: bool,
}

impl SearchState {
    fn new() -> Self {
        Self {
            body: String::new(),
            body_budget: MAX_OUTPUT_BYTES.saturating_sub(TRUNCATION_FOOTER_RESERVE),
            matched_lines: 0,
            matched_files: 0,
            truncated: false,
        }
    }

    fn push_line(&mut self, line: &str) -> ControlFlow<()> {
        let separator_len = usize::from(!self.body.is_empty());
        if !self.body.is_empty() && self.body.len() + separator_len + line.len() > self.body_budget
        {
            self.truncated = true;
            return ControlFlow::Break(());
        }
        if !self.body.is_empty() {
            self.body.push('\n');
        }
        self.body.push_str(line);
        ControlFlow::Continue(())
    }
}

fn compile_glob_filter(pattern: &str) -> Result<GlobMatcher, ToolError> {
    if pattern.trim().is_empty() {
        return Err(ToolError::InvalidArgs("glob must not be empty".into()));
    }
    let normalized = if pattern.contains('/') {
        pattern.to_owned()
    } else {
        format!("**/{pattern}")
    };
    GlobBuilder::new(&normalized)
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|err| ToolError::InvalidArgs(format!("invalid glob pattern: {err}")))
}

fn run_search(params: &SearchParams) -> Result<SearchState, ToolError> {
    let mut state = SearchState::new();

    if !params.is_dir {
        let display_path = params
            .base_prefix
            .as_deref()
            .unwrap_or_else(|| {
                params
                    .root
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(".")
            })
            .replace('\\', "/");

        if let Some(matcher) = &params.glob_filter
            && !matcher.is_match(Path::new(&display_path))
        {
            return Ok(state);
        }

        _ = search_file(&params.root, &display_path, params, &mut state)?;
        return Ok(state);
    }

    let walker = build_file_walker(&params.root, false).build();
    for entry in walker {
        if params.cancel.is_cancelled() {
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(&params.root) else {
            continue;
        };
        if let Some(matcher) = &params.glob_filter
            && !matcher.is_match(rel)
        {
            continue;
        }

        let display_path = format_relative_display_path(params.base_prefix.as_deref(), rel);
        let Ok(flow) = search_file(entry.path(), &display_path, params, &mut state) else {
            continue;
        };
        if flow.is_break() {
            break;
        }
    }

    Ok(state)
}

fn search_file(
    file_path: &Path,
    display_path: &str,
    params: &SearchParams,
    state: &mut SearchState,
) -> io::Result<ControlFlow<()>> {
    let mut file = File::open(file_path)?;
    let Some(prefix) = sniff_text_prefix(&mut file)? else {
        return Ok(ControlFlow::Continue(()));
    };

    let mut reader = BufReader::new(Cursor::new(prefix).chain(file));
    let mut raw = Vec::new();
    let mut before_buf: VecDeque<(usize, String)> = VecDeque::with_capacity(params.context);
    let mut last_emitted_line: Option<usize> = None;
    let mut after_remaining = 0usize;
    let mut file_has_match = false;
    let mut line_no = 0usize;

    loop {
        if params.cancel.is_cancelled() {
            return Ok(ControlFlow::Break(()));
        }
        raw.clear();
        let bytes_read = reader.read_until(b'\n', &mut raw)?;
        if bytes_read == 0 {
            break;
        }
        line_no += 1;

        let line = decode_line(&raw, line_no == 1);
        let is_match = params.regex.is_match(&line);

        if is_match {
            if params.files_only {
                if state.matched_files >= params.limit {
                    state.truncated = true;
                    return Ok(ControlFlow::Break(()));
                }
                if state.push_line(display_path).is_break() {
                    return Ok(ControlFlow::Break(()));
                }
                state.matched_files += 1;
                return Ok(ControlFlow::Continue(()));
            }

            if state.matched_lines >= params.limit {
                state.truncated = true;
                return Ok(ControlFlow::Break(()));
            }

            let checkpoint = state.body.len();
            if params.context > 0 {
                let first_to_emit = before_buf.front().map_or(line_no, |(n, _)| *n);
                let needs_separator = match last_emitted_line {
                    Some(prev) => first_to_emit > prev + 1,
                    None => !state.body.is_empty(),
                };
                if needs_separator && state.push_line("--").is_break() {
                    if checkpoint > 0 {
                        state.body.truncate(checkpoint);
                    }
                    return Ok(ControlFlow::Break(()));
                }
            }

            for (ctx_no, ctx_line) in before_buf.drain(..) {
                let formatted = format_context_line(display_path, ctx_no, &ctx_line);
                if state.push_line(&formatted).is_break() {
                    if checkpoint > 0 {
                        state.body.truncate(checkpoint);
                    }
                    return Ok(ControlFlow::Break(()));
                }
            }

            let formatted = format_match_line(display_path, line_no, &line);
            if state.push_line(&formatted).is_break() {
                if checkpoint > 0 {
                    state.body.truncate(checkpoint);
                }
                return Ok(ControlFlow::Break(()));
            }
            last_emitted_line = Some(line_no);
            state.matched_lines += 1;
            if !file_has_match {
                file_has_match = true;
                state.matched_files += 1;
            }
            after_remaining = params.context;
        } else if after_remaining > 0 {
            let formatted = format_context_line(display_path, line_no, &line);
            if state.push_line(&formatted).is_break() {
                return Ok(ControlFlow::Break(()));
            }
            last_emitted_line = Some(line_no);
            after_remaining -= 1;
        } else if params.context > 0 {
            if before_buf.len() == params.context {
                before_buf.pop_front();
            }
            before_buf.push_back((line_no, line));
        }
    }

    Ok(ControlFlow::Continue(()))
}

fn sniff_text_prefix(file: &mut File) -> io::Result<Option<Vec<u8>>> {
    let mut buf = vec![0u8; BINARY_SNIFF_BYTES];
    let mut len = 0usize;

    while len < BINARY_SNIFF_BYTES {
        let read = file.read(&mut buf[len..])?;
        if read == 0 {
            break;
        }
        len += read;
    }

    buf.truncate(len);
    if buf.contains(&0) {
        return Ok(None);
    }
    Ok(Some(buf))
}

fn decode_line(raw: &[u8], is_first_line: bool) -> String {
    let text = String::from_utf8_lossy(raw);
    let line = text.strip_suffix('\n').unwrap_or(&text);
    let line = line.strip_suffix('\r').unwrap_or(line);
    let line = if is_first_line {
        line.strip_prefix('\u{FEFF}').unwrap_or(line)
    } else {
        line
    };
    line.to_owned()
}

fn format_match_line(path: &str, line_no: usize, line: &str) -> String {
    let bounded = truncate_line(line);
    format!("{path}:{line_no}:{bounded}")
}

fn format_context_line(path: &str, line_no: usize, line: &str) -> String {
    let bounded = truncate_line(line);
    format!("{path}-{line_no}-{bounded}")
}

fn truncate_line(line: &str) -> String {
    if line.len() <= MAX_LINE_BYTES {
        return line.to_owned();
    }
    let end = line.floor_char_boundary(MAX_LINE_BYTES);
    let prefix = &line[..end];
    format!("{prefix}...")
}

fn build_grep_output(
    pattern: &str,
    path: Option<&str>,
    files_only: bool,
    state: &SearchState,
) -> ToolOutput {
    let mut display = ToolDisplay::default();
    if let Some(summary) = format_search_summary(pattern, path) {
        display = display.with_summary(summary);
    }

    if state.matched_files == 0 {
        return ToolOutput::ok("No matches found.").with_display(display.with_preview("0 matches"));
    }

    let preview = if files_only {
        let files = state.matched_files;
        if state.truncated {
            format!("{files}+ files")
        } else {
            let file_word = if files == 1 { "file" } else { "files" };
            format!("{files} {file_word}")
        }
    } else {
        let matches = state.matched_lines;
        let files = state.matched_files;
        if state.truncated {
            format!("{matches}+ matches in {files}+ files")
        } else {
            let match_word = if matches == 1 { "match" } else { "matches" };
            let file_word = if files == 1 { "file" } else { "files" };
            format!("{matches} {match_word} in {files} {file_word}")
        }
    };

    let mut content = state.body.clone();
    if state.truncated {
        if files_only {
            let files = state.matched_files;
            let file_word = if files == 1 { "file" } else { "files" };
            _ = write!(
                content,
                "\n[Output truncated at {files} {file_word}. Narrow pattern, glob, or path to see more.]"
            );
        } else {
            let matches = state.matched_lines;
            let match_word = if matches == 1 { "match" } else { "matches" };
            _ = write!(
                content,
                "\n[Output truncated at {matches} {match_word}. Narrow pattern, glob, or path to see more.]"
            );
        }
    }

    let display = display.with_preview(preview).with_block(clamped_text_block(
        None,
        &state.body,
        false,
        state.truncated,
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
    use crate::test_support::{format_snapshot_matrix, format_tool_error, format_tool_output};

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
        fs::write(dir.path().join("ignored.txt"), "needle in ignored\n")
            .expect("write ignored.txt");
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
        assert!(limited.content.starts_with(
            "a.txt:2:match alpha\na.txt:6:match beta\n[Output truncated at 2 matches."
        ));
    }

    #[tokio::test]
    async fn grep_byte_budget_truncation_drops_incomplete_context_hunk() {
        let dir = tempdir().expect("tempdir");
        let pad = "p".repeat(300);
        let mut content = String::new();
        for idx in 0..80 {
            _ = writeln!(content, "pre-a-{idx} {pad}");
            _ = writeln!(content, "pre-b-{idx} {pad}");
            _ = writeln!(content, "match-{idx} {pad}");
            _ = writeln!(content, "post-a-{idx} {pad}");
            _ = writeln!(content, "post-b-{idx} {pad}");
            _ = writeln!(content, "gap-{idx}");
        }
        fs::write(dir.path().join("big.txt"), content).expect("write big.txt");

        let ctx = ToolContext::new(dir.path());
        let out = execute(
            &ctx,
            json!({ "pattern": "match-", "path": "big.txt", "context": 2, "limit": 500 }),
        )
        .await
        .expect("byte-budget grep");

        let (body, footer) = out
            .content
            .rsplit_once("\n[Output truncated at ")
            .expect("truncation footer");
        assert!(footer.contains("matches."));
        let last_line = body.lines().last().expect("non-empty body");
        assert_ne!(last_line, "--", "must not leave dangling separator");
        assert!(
            !last_line.contains("pre-a-") && !last_line.contains("pre-b-"),
            "must not leave orphaned before-context line: {last_line}"
        );
    }

    #[tokio::test]
    async fn grep_truncates_overlong_matching_lines() {
        let dir = tempdir().expect("tempdir");
        let filler = "x".repeat(MAX_LINE_BYTES + 64);
        let long = format!("prefix {filler} needle");
        fs::write(dir.path().join("long.txt"), format!("{long}\n")).expect("write long.txt");

        let ctx = ToolContext::new(dir.path());
        let out = execute(&ctx, json!({ "pattern": "needle" }))
            .await
            .expect("grep long line");
        assert!(out.content.starts_with("long.txt:1:prefix "));
        assert!(out.content.ends_with("..."));
        assert!(out.content.len() < long.len());
    }

    #[tokio::test]
    async fn grep_rejects_invalid_args() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let cases = [
            ("empty pattern", json!({ "pattern": "" })),
            ("invalid regex", json!({ "pattern": "(unclosed" })),
            ("blank path", json!({ "pattern": "ok", "path": "  " })),
            ("blank glob", json!({ "pattern": "ok", "glob": "  " })),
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
}
