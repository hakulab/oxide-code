//! `grep` tool for searching file contents with regular expressions or literal strings while
//! respecting `.gitignore` and `.ignore` rules.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read as _};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use globset::GlobMatcher;
use ox_protocol::plugin::ToolDefinition;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::display::clamped_text_block;
use crate::{
    BINARY_SNIFF_BYTES, MAX_OUTPUT_BYTES, TRUNCATION_FOOTER_RESERVE, ToolContext, ToolDisplay,
    ToolError, ToolOutput, build_file_walker, compile_glob_pattern, format_relative_display_path,
    format_search_summary, parse_args, resolve_optional_path,
};

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;
const MAX_MATCHES_PER_FILE: usize = 20;
const MAX_CONTEXT: usize = 10;
const MAX_LINE_BYTES: usize = 512;
const MAX_READ_LINE_BYTES: usize = 64 * 1024;
const MAX_WALK_FILE_SIZE: u64 = 4 * 1024 * 1024;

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
    include_hidden: Option<bool>,
}

/// Returns the manifest definition for the `grep` tool.
pub(crate) fn spec() -> ToolDefinition {
    ToolDefinition {
        name: "grep".to_owned(),
        description: "Search file contents line-by-line using Rust regex syntax (single-line, no lookaround or backreferences) or a literal string, respecting .gitignore and .ignore rules.".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Single-line Rust regex pattern to search for (or literal string when literal is true). Multiline patterns containing newlines are rejected."
                },
                "path": {
                    "type": "string",
                    "description": r#"Optional file or directory to search (relative to cwd or absolute, defaults to ".")."#
                },
                "glob": {
                    "type": "string",
                    "description": r#"Optional relative glob pattern to filter searched files (for example, "*.rs" or "src/**/*.toml")."#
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
        display_arg: Some("pattern".to_owned()),
    }
}

/// Executes the `grep` tool with the given context and JSON arguments.
pub(crate) async fn execute(ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
    let args: GrepArgs = parse_args(args)?;

    if args.pattern.is_empty() {
        return Err(ToolError::InvalidArgs("pattern must not be empty".into()));
    }
    if args.pattern.contains(['\n', '\r']) {
        return Err(ToolError::InvalidArgs(
            "pattern must be single-line (newlines are not supported)".into(),
        ));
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
        Some(pattern) => Some(compile_glob_pattern(pattern, "glob")?),
        None => None,
    };

    let meta = tokio::fs::metadata(&search_root).await?;
    let is_dir = meta.is_dir();
    if !is_dir && !meta.is_file() {
        let display_root = base_prefix.as_deref().unwrap_or(".");
        return Err(ToolError::InvalidArgs(format!(
            "path is not a regular file or directory: {display_root}"
        )));
    }

    let params = SearchParams {
        root: search_root,
        base_prefix: base_prefix.clone(),
        is_dir,
        regex,
        glob_filter,
        context: args.context.unwrap_or(0).min(MAX_CONTEXT),
        limit: args.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT),
        files_only: args.files_only,
        include_hidden: args.include_hidden.unwrap_or(true),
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
    include_hidden: bool,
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

    let walker = build_file_walker(&params.root, params.include_hidden).build();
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
        if entry
            .metadata()
            .is_ok_and(|meta| meta.len() > MAX_WALK_FILE_SIZE)
        {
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
    let mut file_matches = 0usize;
    let mut line_no = 0usize;

    loop {
        if params.cancel.is_cancelled() {
            return Ok(ControlFlow::Break(()));
        }
        let Some(line_truncated) = read_line_capped(&mut reader, &mut raw, MAX_READ_LINE_BYTES)?
        else {
            break;
        };
        line_no += 1;

        let line = decode_line(&raw, line_no == 1, line_truncated);
        let first_match = params.regex.find(&line);

        if let Some(matched) = first_match {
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

            if params.is_dir && file_matches >= MAX_MATCHES_PER_FILE {
                state.truncated = true;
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
                let formatted = format!("{display_path}-{ctx_no}-{ctx_line}");
                if state.push_line(&formatted).is_break() {
                    if checkpoint > 0 {
                        state.body.truncate(checkpoint);
                    }
                    return Ok(ControlFlow::Break(()));
                }
            }

            let formatted = format_match_line(
                display_path,
                line_no,
                &line,
                (matched.start(), matched.end()),
            );
            if state.push_line(&formatted).is_break() {
                if checkpoint > 0 {
                    state.body.truncate(checkpoint);
                }
                return Ok(ControlFlow::Break(()));
            }
            last_emitted_line = Some(line_no);
            state.matched_lines += 1;
            if file_matches == 0 {
                state.matched_files += 1;
            }
            file_matches += 1;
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
            before_buf.push_back((line_no, truncate_line(&line, None)));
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

fn read_line_capped<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<Option<bool>> {
    out.clear();
    let mut saw_any = false;
    let mut truncated = false;

    loop {
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if chunk.is_empty() {
            break;
        }
        saw_any = true;

        let (slice, found_newline) = match chunk.iter().position(|&b| b == b'\n') {
            Some(pos) => (&chunk[..=pos], true),
            None => (chunk, false),
        };

        let remaining = max_bytes.saturating_sub(out.len());
        if remaining > 0 {
            let to_copy = slice.len().min(remaining);
            out.extend_from_slice(&slice[..to_copy]);
            if to_copy < slice.len() {
                truncated = true;
            }
        } else {
            truncated = true;
        }

        let consumed = slice.len();
        reader.consume(consumed);
        if found_newline {
            break;
        }
    }

    Ok(saw_any.then_some(truncated))
}

fn decode_line(raw: &[u8], is_first_line: bool, truncated: bool) -> Cow<'_, str> {
    let trimmed = raw.strip_suffix(b"\n").unwrap_or(raw);
    let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
    let trimmed = if is_first_line {
        trimmed
            .strip_prefix("\u{FEFF}".as_bytes())
            .unwrap_or(trimmed)
    } else {
        trimmed
    };
    let trimmed = if truncated {
        match std::str::from_utf8(trimmed) {
            Err(err) if err.error_len().is_none() => &trimmed[..err.valid_up_to()],
            Ok(_) | Err(_) => trimmed,
        }
    } else {
        trimmed
    };
    String::from_utf8_lossy(trimmed)
}

fn format_match_line(path: &str, line_no: usize, line: &str, match_span: (usize, usize)) -> String {
    let bounded = truncate_line(line, Some(match_span));
    format!("{path}:{line_no}:{bounded}")
}

fn format_context_line(path: &str, line_no: usize, line: &str) -> String {
    let bounded = truncate_line(line, None);
    format!("{path}-{line_no}-{bounded}")
}

fn truncate_line(line: &str, match_span: Option<(usize, usize)>) -> String {
    if line.len() <= MAX_LINE_BYTES {
        return line.to_owned();
    }

    let Some((m_start, m_end)) = match_span else {
        let end = line.floor_char_boundary(MAX_LINE_BYTES);
        let prefix = &line[..end];
        return format!("{prefix}...");
    };

    if m_end <= MAX_LINE_BYTES {
        let end = line.floor_char_boundary(MAX_LINE_BYTES);
        let prefix = &line[..end];
        return format!("{prefix}...");
    }

    let match_len = m_end.saturating_sub(m_start);
    let half_pad = MAX_LINE_BYTES.saturating_sub(match_len) / 2;
    let mut raw_start = m_start.saturating_sub(half_pad);
    let raw_end = (raw_start + MAX_LINE_BYTES).min(line.len());
    if raw_end == line.len() {
        raw_start = line.len().saturating_sub(MAX_LINE_BYTES);
    }

    let start = line.ceil_char_boundary(raw_start);
    let end = line.floor_char_boundary(raw_end);
    let (start, end) = if start < end {
        (start, end)
    } else {
        let fallback_start = line.floor_char_boundary(m_start);
        let fallback_end =
            line.floor_char_boundary((fallback_start + MAX_LINE_BYTES).min(line.len()));
        (fallback_start, fallback_end)
    };

    let snippet = &line[start..end];
    let lead = if start > 0 { "..." } else { "" };
    let tail = if end < line.len() { "..." } else { "" };
    format!("{lead}{snippet}{tail}")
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
