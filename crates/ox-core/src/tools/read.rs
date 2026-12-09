//! Built-in `read` tool for reading line-numbered file contents.

use std::fmt::Write as _;
use std::io::Cursor;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _, BufReader};

use crate::message::ToolSpec;
use crate::tools::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, MAX_OUTPUT_BYTES, TRUNCATION_NOTICE, Tool,
    ToolContext, ToolDisplay, ToolError, ToolOutput, lang_from_path,
};

/// Default maximum number of lines returned when `limit` is omitted.
pub const DEFAULT_MAX_LINES: usize = 2000;

/// Maximum prefix size inspected for NUL bytes to reject binary files.
const BINARY_SNIFF_BYTES: usize = 8 * 1024;

/// Built-in tool that reads a file with 1-indexed line numbers and records the read.
#[derive(Debug, Default, Clone, Copy)]
pub struct ReadTool;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[async_trait]
impl Tool for ReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: "Read a file from disk with 1-indexed line numbers.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file to read (relative to cwd or absolute)."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-indexed starting line number."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional maximum number of lines to return."
                    }
                },
                "required": ["path"]
            }),
            deferred: false,
            display_arg: Some("path".into()),
        }
    }

    async fn execute(&self, ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        let args: ReadArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

        if args.path.trim().is_empty() {
            return Err(ToolError::InvalidArgs("path must not be empty".into()));
        }
        if args.offset == Some(0) {
            return Err(ToolError::InvalidArgs(
                "offset must be a 1-indexed line number (>= 1)".into(),
            ));
        }
        if args.limit == Some(0) {
            return Err(ToolError::InvalidArgs("limit must be >= 1".into()));
        }

        let resolved = ctx.resolve_path(&args.path);
        let mut file = tokio::fs::File::open(&resolved).await?;
        let prefix = sniff_binary_prefix(&mut file, &args.path).await?;

        // Record the metadata stamp before reading the body so concurrent writes trigger drift.
        ctx.file_tracker.record_read(&resolved)?;

        let reader = BufReader::new(Cursor::new(prefix).chain(file));
        let start_idx = args.offset.unwrap_or(1).saturating_sub(1);
        let max_lines = args.limit.unwrap_or(DEFAULT_MAX_LINES);
        let read = read_lines_bounded(reader, start_idx, max_lines).await?;

        let display = build_read_display(&args.path, start_idx, &read);
        Ok(ToolOutput::ok(read.output).with_display(display))
    }
}

struct ReadSlice {
    output: String,
    collected: usize,
    total_lines: usize,
    stopped_early: bool,
    display_content: String,
    display_truncated: bool,
}

async fn read_lines_bounded<R: AsyncBufRead + Unpin>(
    mut reader: R,
    start_idx: usize,
    max_lines: usize,
) -> Result<ReadSlice, std::io::Error> {
    let mut raw_line = String::new();
    let mut output = String::new();
    let mut display_content = String::new();
    let mut display_lines = 0usize;
    let mut display_truncated = false;
    let mut line_idx = 0usize;
    let mut collected = 0usize;
    let mut total_lines = 0usize;
    let mut stopped_early = false;
    let mut single_line_truncated = false;

    loop {
        raw_line.clear();
        let bytes_read = reader.read_line(&mut raw_line).await?;
        if bytes_read == 0 {
            break;
        }

        if line_idx < start_idx {
            line_idx += 1;
            continue;
        }

        if collected >= max_lines {
            total_lines = line_idx + 1 + count_remaining_lines(&mut reader).await?;
            stopped_early = true;
            break;
        }

        let line = raw_line.strip_suffix('\n').unwrap_or(&raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let line = if line_idx == 0 {
            line.strip_prefix('\u{FEFF}').unwrap_or(line)
        } else {
            line
        };

        let line_no = line_idx + 1;
        let formatted = format!("{line_no}\t{line}");
        let separator_len = usize::from(!output.is_empty());

        if !output.is_empty() && output.len() + separator_len + formatted.len() > MAX_OUTPUT_BYTES {
            total_lines = line_idx + 1 + count_remaining_lines(&mut reader).await?;
            stopped_early = true;
            break;
        }
        if output.is_empty() && formatted.len() > MAX_OUTPUT_BYTES {
            let end = formatted.floor_char_boundary(MAX_OUTPUT_BYTES);
            output.push_str(&formatted[..end]);
            append_display_line(
                &mut display_content,
                &mut display_lines,
                &mut display_truncated,
                line,
            );
            display_truncated = true;
            line_idx += 1;
            collected += 1;
            total_lines = line_idx + count_remaining_lines(&mut reader).await?;
            single_line_truncated = true;
            stopped_early = true;
            break;
        }

        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&formatted);
        append_display_line(
            &mut display_content,
            &mut display_lines,
            &mut display_truncated,
            line,
        );
        line_idx += 1;
        collected += 1;
    }

    if stopped_early {
        let start_line = start_idx + 1;
        let end_line = start_idx + collected;
        let next_offset = end_line + 1;
        if single_line_truncated {
            output.push_str(TRUNCATION_NOTICE);
        }
        if end_line < total_lines {
            _ = write!(
                output,
                "\n[Showing lines {start_line}-{end_line} of {total_lines}. Use offset={next_offset} to continue.]"
            );
        }
    }

    Ok(ReadSlice {
        output,
        collected,
        total_lines,
        stopped_early,
        display_content,
        display_truncated,
    })
}

fn build_read_display(path: &str, start_idx: usize, read: &ReadSlice) -> ToolDisplay {
    let start_line = start_idx + 1;
    let end_line = start_idx + read.collected;
    let preview = if read.collected == 0 {
        "0 lines".to_owned()
    } else if read.stopped_early {
        format!("lines {start_line}-{end_line} of {}", read.total_lines)
    } else if start_idx > 0 {
        format!("lines {start_line}-{end_line}")
    } else if read.collected == 1 {
        "1 line".to_owned()
    } else {
        format!("{} lines", read.collected)
    };

    let mut display = ToolDisplay::default()
        .with_summary(path.to_owned())
        .with_preview(preview);
    if read.collected > 0 {
        display = display.with_block(DisplayBlock::Code {
            lang: lang_from_path(path),
            title: None,
            start_line: Some(start_line),
            content: read.display_content.clone(),
            truncated: read.display_truncated,
        });
    }
    display
}

fn append_display_line(buf: &mut String, line_count: &mut usize, truncated: &mut bool, line: &str) {
    if *truncated {
        return;
    }
    if *line_count >= MAX_DISPLAY_LINES {
        *truncated = true;
        return;
    }
    if *line_count == 0 {
        if line.len() > MAX_DISPLAY_BYTES {
            let end = line.floor_char_boundary(MAX_DISPLAY_BYTES);
            buf.push_str(&line[..end]);
            *line_count = 1;
            *truncated = true;
            return;
        }
        buf.push_str(line);
        *line_count = 1;
        return;
    }
    if buf.len() + 1 + line.len() > MAX_DISPLAY_BYTES {
        *truncated = true;
        return;
    }
    buf.push('\n');
    buf.push_str(line);
    *line_count += 1;
}

async fn sniff_binary_prefix(
    file: &mut tokio::fs::File,
    display_path: &str,
) -> Result<Vec<u8>, ToolError> {
    let mut buf = vec![0u8; BINARY_SNIFF_BYTES];
    let mut len = 0usize;

    while len < BINARY_SNIFF_BYTES {
        let read = file.read(&mut buf[len..]).await?;
        if read == 0 {
            break;
        }
        len += read;
    }

    buf.truncate(len);
    if buf.contains(&0) {
        return Err(ToolError::PreconditionFailed(format!(
            "cannot read binary file: {display_path}"
        )));
    }

    Ok(buf)
}

async fn count_remaining_lines<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<usize, std::io::Error> {
    let mut lines = 0usize;
    let mut saw_any = false;
    let mut last_byte = b'\n';

    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            break;
        }
        saw_any = true;
        for &byte in chunk {
            if byte == b'\n' {
                lines += 1;
            }
        }
        last_byte = chunk[chunk.len() - 1];
        let consumed = chunk.len();
        reader.consume(consumed);
    }

    if saw_any && last_byte != b'\n' {
        lines += 1;
    }

    Ok(lines)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use indoc::indoc;
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn read_full_and_sliced_file_records_tracker() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        fs::write(
            &file,
            indoc! {"
                alpha
                beta
                gamma
                delta
            "},
        )
        .unwrap();

        let ctx = ToolContext::new(dir.path());
        let tool = ReadTool;

        let full = tool
            .execute(&ctx, json!({ "path": "notes.txt" }))
            .await
            .unwrap();
        assert!(!full.is_error);
        assert_eq!(full.content, "1\talpha\n2\tbeta\n3\tgamma\n4\tdelta");
        ctx.file_tracker.check_unchanged(&file).unwrap();

        let sliced = tool
            .execute(
                &ctx,
                json!({ "path": "notes.txt", "offset": 2, "limit": 2 }),
            )
            .await
            .unwrap();
        assert_eq!(
            sliced.content,
            "2\tbeta\n3\tgamma\n[Showing lines 2-3 of 4. Use offset=4 to continue.]"
        );
        let sliced_display = sliced.display.expect("sliced read should set display");
        assert_eq!(sliced_display.summary.as_deref(), Some("notes.txt"));
        assert_eq!(sliced_display.preview.as_deref(), Some("lines 2-3 of 4"));
        assert_eq!(
            sliced_display.blocks,
            vec![DisplayBlock::Code {
                lang: Some("txt".into()),
                title: None,
                start_line: Some(2),
                content: "beta\ngamma".into(),
                truncated: false,
            }]
        );

        let tail = tool
            .execute(
                &ctx,
                json!({ "path": "notes.txt", "offset": 4, "limit": 2 }),
            )
            .await
            .unwrap();
        assert_eq!(tail.content, "4\tdelta");
        let tail_display = tail.display.expect("tail read should set display");
        assert_eq!(tail_display.preview.as_deref(), Some("lines 4-4"));

        assert_eq!(tool.spec().display_arg.as_deref(), Some("path"));
        let full_display = full.display.expect("full read should set display");
        assert_eq!(full_display.summary.as_deref(), Some("notes.txt"));
        assert_eq!(full_display.preview.as_deref(), Some("4 lines"));
        assert_eq!(
            full_display.blocks,
            vec![DisplayBlock::Code {
                lang: Some("txt".into()),
                title: None,
                start_line: Some(1),
                content: "alpha\nbeta\ngamma\ndelta".into(),
                truncated: false,
            }]
        );
    }

    #[tokio::test]
    async fn read_strips_utf8_bom_on_line_one() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("bom.txt");
        fs::write(&file, "\u{FEFF}first\nsecond\n").unwrap();

        let ctx = ToolContext::new(dir.path());
        let out = ReadTool
            .execute(&ctx, json!({ "path": "bom.txt" }))
            .await
            .unwrap();

        assert_eq!(out.content, "1\tfirst\n2\tsecond");
    }

    #[tokio::test]
    async fn read_rejects_binary_file() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("blob.bin");
        fs::write(&file, b"hello\x00world").unwrap();

        let ctx = ToolContext::new(dir.path());
        let err = ReadTool
            .execute(&ctx, json!({ "path": "blob.bin" }))
            .await
            .unwrap_err();

        assert!(
            matches!(err, ToolError::PreconditionFailed(msg) if msg == "cannot read binary file: blob.bin")
        );
    }

    #[tokio::test]
    async fn read_handles_empty_file_and_offset_past_eof() {
        let dir = tempdir().unwrap();
        let empty = dir.path().join("empty.txt");
        fs::write(&empty, "").unwrap();
        let short = dir.path().join("short.txt");
        fs::write(&short, "one\ntwo\n").unwrap();

        let ctx = ToolContext::new(dir.path());
        let tool = ReadTool;

        let empty_out = tool
            .execute(&ctx, json!({ "path": "empty.txt" }))
            .await
            .unwrap();
        assert_eq!(empty_out.content, "");
        let empty_display = empty_out.display.expect("empty read should set display");
        assert_eq!(empty_display.preview.as_deref(), Some("0 lines"));
        assert_eq!(empty_display.blocks, []);

        let past_eof = tool
            .execute(&ctx, json!({ "path": "short.txt", "offset": 10 }))
            .await
            .unwrap();
        assert_eq!(past_eof.content, "");

        let leading_blanks = dir.path().join("blanks.rs");
        fs::write(&leading_blanks, "\n\nfn main() {}\n").unwrap();
        let blanks_out = tool
            .execute(&ctx, json!({ "path": "blanks.rs" }))
            .await
            .unwrap();
        assert_eq!(blanks_out.content, "1\t\n2\t\n3\tfn main() {}");
        let blanks_display = blanks_out.display.expect("blanks read should set display");
        assert_eq!(
            blanks_display.blocks,
            vec![DisplayBlock::Code {
                lang: Some("rs".into()),
                title: None,
                start_line: Some(1),
                content: "\n\nfn main() {}".into(),
                truncated: false,
            }]
        );
    }

    #[tokio::test]
    async fn read_truncates_large_output_with_continuation_footer() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("big.txt");
        let line = "x".repeat(100);
        let content = format!("{line}\n").repeat(1000);
        fs::write(&file, content).unwrap();

        let ctx = ToolContext::new(dir.path());
        let tool = ReadTool;

        let out = tool
            .execute(&ctx, json!({ "path": "big.txt" }))
            .await
            .unwrap();

        let (body, footer) = out
            .content
            .rsplit_once('\n')
            .expect("truncated output should include continuation footer");
        let shown_lines = body.lines().count();
        let next_offset = shown_lines + 1;

        assert!(body.len() <= MAX_OUTPUT_BYTES);
        assert_eq!(
            footer,
            format!(
                "[Showing lines 1-{shown_lines} of 1000. Use offset={next_offset} to continue.]"
            )
        );
        let display = out.display.expect("large read should set display");
        match &display.blocks[0] {
            DisplayBlock::Code {
                content,
                truncated,
                start_line,
                ..
            } => {
                assert_eq!(*start_line, Some(1));
                assert!(*truncated);
                assert!(content.lines().count() <= MAX_DISPLAY_LINES);
                assert!(content.len() <= MAX_DISPLAY_BYTES);
            }
            other => panic!("expected Code block, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn read_handles_oversized_single_line_and_missing_trailing_newline() {
        let dir = tempdir().unwrap();
        let long_line = "a".repeat(MAX_OUTPUT_BYTES + 128);
        let sole = dir.path().join("sole.txt");
        fs::write(&sole, &long_line).unwrap();
        let followed = dir.path().join("followed.txt");
        fs::write(&followed, format!("{long_line}\nsecond")).unwrap();
        let no_eof_nl = dir.path().join("no_nl.txt");
        fs::write(&no_eof_nl, "one\ntwo\nthree").unwrap();

        let ctx = ToolContext::new(dir.path());
        let tool = ReadTool;

        let sole_out = tool
            .execute(&ctx, json!({ "path": "sole.txt" }))
            .await
            .unwrap();
        assert!(sole_out.content.ends_with(TRUNCATION_NOTICE));
        assert!(!sole_out.content.contains("Use offset="));

        let followed_out = tool
            .execute(&ctx, json!({ "path": "followed.txt" }))
            .await
            .unwrap();
        assert!(followed_out.content.contains(TRUNCATION_NOTICE));
        assert!(
            followed_out
                .content
                .ends_with("\n[Showing lines 1-1 of 2. Use offset=2 to continue.]")
        );

        let sliced = tool
            .execute(&ctx, json!({ "path": "no_nl.txt", "limit": 1 }))
            .await
            .unwrap();
        assert_eq!(
            sliced.content,
            "1\tone\n[Showing lines 1-1 of 3. Use offset=2 to continue.]"
        );
    }

    #[tokio::test]
    async fn read_rejects_invalid_args() {
        let dir = tempdir().unwrap();
        let ctx = ToolContext::new(dir.path());
        let tool = ReadTool;

        let cases = [
            ("blank path", json!({ "path": "   " })),
            ("zero offset", json!({ "path": "x.txt", "offset": 0 })),
            ("zero limit", json!({ "path": "x.txt", "limit": 0 })),
            ("unknown field", json!({ "path": "a.txt", "extra": 1 })),
        ];
        for (label, args) in cases {
            let err = tool.execute(&ctx, args).await.expect_err(label);
            assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
        }
    }
}
