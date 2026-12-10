//! `read` tool for reading line-numbered file contents.

use std::fmt::Write as _;
use std::io::Cursor;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _, BufReader};

use crate::fs::resolve_non_empty_path;
use crate::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, MAX_OUTPUT_BYTES, TRUNCATION_NOTICE,
    ToolContext, ToolDisplay, ToolError, ToolOutput, lang_from_path,
};

/// Default maximum number of lines returned when `limit` is omitted.
pub const DEFAULT_MAX_LINES: usize = 2000;

/// Maximum prefix size inspected for NUL bytes to reject binary files.
const BINARY_SNIFF_BYTES: usize = 8 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

/// Returns the JSON manifest entry for the `read` tool.
pub fn spec() -> Value {
    json!({
        "name": "read",
        "description": "Read a file from disk with 1-indexed line numbers.",
        "input_schema": {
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
        },
        "deferred": false,
        "display_arg": "path"
    })
}

/// Executes the `read` tool with the given context and JSON arguments.
pub async fn execute(ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
    let args: ReadArgs =
        serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

    let resolved = resolve_non_empty_path(ctx, &args.path)?;
    if args.offset == Some(0) {
        return Err(ToolError::InvalidArgs(
            "offset must be a 1-indexed line number (>= 1)".into(),
        ));
    }
    if args.limit == Some(0) {
        return Err(ToolError::InvalidArgs("limit must be >= 1".into()));
    }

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

struct ReadSlice {
    output: String,
    collected: usize,
    total_lines: usize,
    stopped_early: bool,
    display_content: String,
    display_lines: usize,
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

    if !stopped_early {
        total_lines = line_idx;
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
        display_lines,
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
        let omitted = read
            .total_lines
            .saturating_sub(start_idx + read.display_lines);
        display = display.with_block(DisplayBlock::Code {
            lang: lang_from_path(path),
            title: None,
            start_line: Some(start_line),
            content: read.display_content.clone(),
            truncated: read.display_truncated,
            omitted_lines: (read.display_truncated && omitted > 0).then_some(omitted),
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
    use crate::test_support::{format_snapshot_matrix, format_tool_error, format_tool_output};

    #[tokio::test]
    async fn read_full_and_sliced_file_records_tracker() {
        let dir = tempdir().expect("tempdir");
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
        .expect("write");

        let ctx = ToolContext::new(dir.path());

        let full = execute(&ctx, json!({ "path": "notes.txt" }))
            .await
            .expect("read full");
        assert!(!full.is_error);
        assert_eq!(
            full.content,
            concat!("1\talpha\n", "2\tbeta\n", "3\tgamma\n", "4\tdelta")
        );
        ctx.file_tracker.check_unchanged(&file).expect("tracked");

        let sliced = execute(
            &ctx,
            json!({ "path": "notes.txt", "offset": 2, "limit": 2 }),
        )
        .await
        .expect("read slice");
        assert_eq!(
            sliced.content,
            concat!(
                "2\tbeta\n",
                "3\tgamma\n",
                "[Showing lines 2-3 of 4. Use offset=4 to continue.]",
            )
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
                omitted_lines: None,
            }]
        );

        let tail = execute(
            &ctx,
            json!({ "path": "notes.txt", "offset": 4, "limit": 2 }),
        )
        .await
        .expect("read tail");
        assert_eq!(tail.content, "4\tdelta");
        assert_eq!(
            tail.display.expect("tail display").preview.as_deref(),
            Some("lines 4-4")
        );
    }

    #[tokio::test]
    async fn read_strips_utf8_bom_and_rejects_binary_file() {
        let dir = tempdir().expect("tempdir");
        let bom_file = dir.path().join("bom.txt");
        fs::write(&bom_file, "\u{FEFF}first\nsecond\n").expect("write bom");
        let bin_file = dir.path().join("blob.bin");
        fs::write(&bin_file, b"hello\x00world").expect("write bin");

        let ctx = ToolContext::new(dir.path());
        let out = execute(&ctx, json!({ "path": "bom.txt" }))
            .await
            .expect("read bom");
        assert_eq!(out.content, "1\tfirst\n2\tsecond");

        let err = execute(&ctx, json!({ "path": "blob.bin" }))
            .await
            .expect_err("binary rejected");
        assert!(
            matches!(err, ToolError::PreconditionFailed(msg) if msg == "cannot read binary file: blob.bin")
        );
    }

    #[tokio::test]
    async fn read_handles_empty_large_oversized_and_invalid_args() {
        let dir = tempdir().expect("tempdir");
        fs::write(dir.path().join("empty.txt"), "").expect("write empty");
        fs::write(
            dir.path().join("big.txt"),
            format!("{}\n", "x".repeat(100)).repeat(1000),
        )
        .expect("write big");
        let long_line = "a".repeat(MAX_OUTPUT_BYTES + 128);
        fs::write(dir.path().join("long.txt"), format!("{long_line}\nsecond")).expect("write long");

        let ctx = ToolContext::new(dir.path());

        let empty_out = execute(&ctx, json!({ "path": "empty.txt" }))
            .await
            .expect("read empty");
        assert_eq!(empty_out.content, "");
        let empty_display = empty_out.display.expect("empty display");
        assert_eq!(empty_display.preview.as_deref(), Some("0 lines"));
        assert_eq!(empty_display.blocks, []);

        let big_out = execute(&ctx, json!({ "path": "big.txt" }))
            .await
            .expect("read big");
        assert!(big_out.content.contains("Use offset="));
        let big_display = big_out.display.expect("big display");
        match &big_display.blocks[0] {
            DisplayBlock::Code {
                content,
                truncated,
                omitted_lines,
                ..
            } => {
                assert!(*truncated);
                assert_eq!(*omitted_lines, Some(1000 - content.lines().count()));
            }
            other => panic!("expected Code block, got {other:?}"),
        }

        let long_out = execute(&ctx, json!({ "path": "long.txt" }))
            .await
            .expect("read long");
        assert!(long_out.content.contains(TRUNCATION_NOTICE));
        assert!(
            long_out
                .content
                .ends_with("\n[Showing lines 1-1 of 2. Use offset=2 to continue.]")
        );
        let long_display = long_out.display.expect("long display");
        assert!(matches!(
            long_display.blocks.as_slice(),
            [DisplayBlock::Code {
                truncated: true,
                omitted_lines: Some(1),
                ..
            }]
        ));

        let cases = [
            ("blank path", json!({ "path": "   " })),
            ("zero offset", json!({ "path": "x.txt", "offset": 0 })),
            ("zero limit", json!({ "path": "x.txt", "limit": 0 })),
            ("unknown field", json!({ "path": "a.txt", "extra": 1 })),
        ];
        for (label, args) in cases {
            let err = execute(&ctx, args).await.expect_err(label);
            assert!(matches!(err, ToolError::InvalidArgs(_)), "case `{label}`");
        }
    }

    #[tokio::test]
    async fn read_contract_snapshot() {
        let dir = tempdir().expect("tempdir");
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::write(
            src_dir.join("sample.rs"),
            indoc! {"
                fn greet(name: &str) -> String {
                    let prefix = \"hello\";
                    format!(\"{prefix}, {name}!\")
                }
            "},
        )
        .expect("write sample.rs");
        fs::write(dir.path().join("empty.txt"), "").expect("write empty.txt");
        fs::write(dir.path().join("blob.bin"), b"raw\x00bytes").expect("write blob.bin");

        let ctx = ToolContext::new(dir.path());

        let full = execute(&ctx, json!({ "path": "src/sample.rs" }))
            .await
            .expect("read full");
        let slice = execute(
            &ctx,
            json!({ "path": "src/sample.rs", "offset": 2, "limit": 2 }),
        )
        .await
        .expect("read slice");
        let tail = execute(
            &ctx,
            json!({ "path": "src/sample.rs", "offset": 4, "limit": 2 }),
        )
        .await
        .expect("read tail");
        let empty = execute(&ctx, json!({ "path": "empty.txt" }))
            .await
            .expect("read empty");
        let binary_err = execute(&ctx, json!({ "path": "blob.bin" }))
            .await
            .expect_err("binary rejected");

        insta::assert_snapshot!(format_snapshot_matrix([
            ("full", format_tool_output(&full)),
            ("slice", format_tool_output(&slice)),
            ("tail", format_tool_output(&tail)),
            ("empty", format_tool_output(&empty)),
            ("binary_error", format_tool_error(&binary_err)),
        ]));
    }
}
