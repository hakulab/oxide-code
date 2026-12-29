//! `grep` tool for searching file contents with regular expressions or literal strings while
//! respecting `.gitignore` and `.ignore` rules.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read as _};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use globset::GlobMatcher;
use ox_protocol::plugin::ToolDefinition;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::display::clamped_text_block;
use crate::{
    BINARY_SNIFF_BYTES, MAX_OUTPUT_BYTES, SandboxRuntime, TRUNCATION_FOOTER_RESERVE, ToolContext,
    ToolDisplay, ToolError, ToolOutput, build_file_walker, compile_glob_pattern,
    format_relative_display_path, format_search_summary, parse_args, resolve_optional_path,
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
        parallel_safe: true,
        backgroundable: false,
        subagent_only: false,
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

    let display_root = base_prefix.as_deref().unwrap_or(".");
    ctx.check_read(&search_root, display_root)?;
    let meta = tokio::fs::metadata(&search_root)
        .await
        .map_err(|err| ToolError::path_io(display_root, err))?;
    let is_dir = meta.is_dir();
    if !is_dir && !meta.is_file() {
        return Err(ToolError::InvalidArgs(format!(
            "path is not a regular file or directory: {display_root}"
        )));
    }
    let canonical_root = tokio::fs::canonicalize(&search_root)
        .await
        .map_err(|err| ToolError::path_io(display_root, err))?;
    ctx.check_read(&canonical_root, display_root)?;
    if is_dir {
        _ = tokio::fs::read_dir(&canonical_root)
            .await
            .map_err(|err| ToolError::path_io(display_root, err))?;
    }

    let params = SearchParams {
        root: canonical_root,
        base_prefix: base_prefix.clone(),
        is_dir,
        regex,
        glob_filter,
        context: args.context.unwrap_or(0).min(MAX_CONTEXT),
        limit: args.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT),
        files_only: args.files_only,
        include_hidden: args.include_hidden.unwrap_or(true),
        sandbox: ctx.sandbox.clone(),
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
    sandbox: Option<Arc<SandboxRuntime>>,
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

        let error_path = params.base_prefix.as_deref().unwrap_or(&display_path);
        _ = search_file(&params.root, &display_path, params, &mut state)
            .map_err(|err| ToolError::path_io(error_path, err))?;
        return Ok(state);
    }

    let walker =
        build_file_walker(&params.root, params.include_hidden, params.sandbox.clone()).build();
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
mod tests;
