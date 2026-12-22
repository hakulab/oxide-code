//! `read` tool for reading line-numbered file contents.

use std::fmt::Write as _;
use std::io::{self, Cursor};

use ox_protocol::plugin::ToolDefinition;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _, BufReader};

use crate::{
    BINARY_SNIFF_BYTES, DisplayBlock, FileStamp, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES,
    MAX_OUTPUT_BYTES, TRUNCATION_NOTICE, ToolContext, ToolDisplay, ToolError, ToolOutput,
    lang_from_path, parse_args, resolve_non_empty_path, truncate_display_text,
};

const DEFAULT_MAX_LINES: usize = 2000;
const LINE_READ_CAP_BYTES: usize = MAX_OUTPUT_BYTES + 64;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

/// Returns the manifest definition for the `read` tool.
pub(crate) fn spec() -> ToolDefinition {
    ToolDefinition {
        name: "read".to_owned(),
        description: "Read a file from disk with 1-indexed line numbers.".to_owned(),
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
            "required": ["path"],
            "additionalProperties": false
        }),
        deferred: false,
        read_only: true,
        display_arg: Some("path".to_owned()),
    }
}

/// Executes the `read` tool with the given context and JSON arguments.
pub(crate) async fn execute(ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
    let args: ReadArgs = parse_args(args)?;

    let resolved = resolve_non_empty_path(ctx, &args.path)?;
    if args.offset == Some(0) {
        return Err(ToolError::InvalidArgs(
            "offset must be a 1-indexed line number (>= 1)".into(),
        ));
    }
    if args.limit == Some(0) {
        return Err(ToolError::InvalidArgs("limit must be >= 1".into()));
    }

    // Open non-blocking and capture the metadata stamp before reading the body so concurrent
    // writes trigger drift, but only populate FileTracker once reading succeeds.
    let open_path = resolved.clone();
    let display_path = args.path.clone();
    let (std_file, canonical, stamp) = tokio::task::spawn_blocking(move || {
        let Some(file) = ox_sys::fs::open_regular_nonblocking(&open_path)
            .map_err(|err| ToolError::path_io(&display_path, err))?
        else {
            return Err(ToolError::PreconditionFailed(format!(
                "'{display_path}' is not a regular file"
            )));
        };
        let canonical = std::fs::canonicalize(&open_path)
            .map_err(|err| ToolError::path_io(&display_path, err))?;
        let metadata = file
            .metadata()
            .map_err(|err| ToolError::path_io(&display_path, err))?;
        let stamp = FileStamp::from_metadata(&metadata)
            .map_err(|err| ToolError::path_io(&display_path, err))?;
        Ok((file, canonical, stamp))
    })
    .await
    .map_err(|err| ToolError::Io(io::Error::other(format!("open task failed: {err}"))))??;

    let mut file = tokio::fs::File::from_std(std_file);
    let prefix = sniff_binary_prefix(&mut file, &args.path).await?;

    let reader = BufReader::new(Cursor::new(prefix).chain(file));
    let start_idx = args.offset.unwrap_or(1).saturating_sub(1);
    let max_lines = args.limit.unwrap_or(DEFAULT_MAX_LINES);
    let read = read_lines_bounded(reader, start_idx, max_lines)
        .await
        .map_err(|err| ToolError::path_io(&args.path, err))?;

    if ctx.cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    ctx.file_tracker
        .insert_stamp(ctx.session_id.as_deref(), canonical, stamp);

    let display = build_read_display(&args.path, start_idx, &read);
    Ok(ToolOutput::ok(read.output).with_display(display))
}

struct ReadSlice {
    output: String,
    raw_text: String,
    collected: usize,
    total_lines: usize,
    stopped_early: bool,
    single_line_truncated: bool,
}

async fn read_lines_bounded<R: AsyncBufRead + Unpin>(
    mut reader: R,
    start_idx: usize,
    max_lines: usize,
) -> Result<ReadSlice, io::Error> {
    let mut raw_buf = Vec::new();
    let mut output = String::new();
    let mut raw_text = String::new();
    let mut line_idx = 0usize;
    let mut collected = 0usize;
    let mut total_lines = 0usize;
    let mut stopped_early = false;
    let mut single_line_truncated = false;

    loop {
        let cap = if line_idx < start_idx || collected >= max_lines {
            0
        } else {
            LINE_READ_CAP_BYTES
        };
        let Some(line_truncated) = read_line_capped(&mut reader, &mut raw_buf, cap).await? else {
            break;
        };

        if line_idx < start_idx {
            line_idx += 1;
            continue;
        }

        if collected >= max_lines {
            total_lines = line_idx + 1 + count_remaining_lines(&mut reader).await?;
            stopped_early = true;
            break;
        }

        let raw_line = decode_line_utf8(&mut raw_buf, line_truncated)?;
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let line = if line_idx == 0 {
            line.strip_prefix('\u{FEFF}').unwrap_or(line)
        } else {
            line
        };

        let line_no = line_idx + 1;
        let formatted = format!("{line_no}\t{line}");
        let separator_len = usize::from(!output.is_empty());
        let exceeds_budget = line_truncated || formatted.len() > MAX_OUTPUT_BYTES;

        if !output.is_empty()
            && (line_truncated || output.len() + separator_len + formatted.len() > MAX_OUTPUT_BYTES)
        {
            total_lines = line_idx + 1 + count_remaining_lines(&mut reader).await?;
            stopped_early = true;
            break;
        }
        if output.is_empty() && exceeds_budget {
            let end = formatted.floor_char_boundary(MAX_OUTPUT_BYTES.min(formatted.len()));
            output.push_str(&formatted[..end]);
            let raw_end = line.floor_char_boundary(MAX_OUTPUT_BYTES.min(line.len()));
            raw_text.push_str(&line[..raw_end]);
            line_idx += 1;
            collected += 1;
            total_lines = line_idx + count_remaining_lines(&mut reader).await?;
            single_line_truncated = true;
            stopped_early = true;
            break;
        }

        if !output.is_empty() {
            output.push('\n');
            raw_text.push('\n');
        }
        output.push_str(&formatted);
        raw_text.push_str(line);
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
    } else if collected == 0 && total_lines > 0 && start_idx >= total_lines {
        let start_line = start_idx + 1;
        _ = write!(
            output,
            "[offset {start_line} exceeds file length ({total_lines} lines)]"
        );
    }

    Ok(ReadSlice {
        output,
        raw_text,
        collected,
        total_lines,
        stopped_early,
        single_line_truncated,
    })
}

async fn read_line_capped<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<Option<bool>, io::Error> {
    out.clear();
    let mut saw_any = false;
    let mut truncated = false;

    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            break;
        }
        saw_any = true;

        let (slice, found_newline) = match chunk.iter().position(|&b| b == b'\n') {
            Some(pos) => (&chunk[..=pos], true),
            None => (chunk, false),
        };

        if max_bytes > 0 {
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
        }

        let consumed = slice.len();
        reader.consume(consumed);
        if found_newline {
            break;
        }
    }

    Ok(saw_any.then_some(truncated))
}

fn decode_line_utf8(buf: &mut Vec<u8>, truncated: bool) -> Result<&str, io::Error> {
    if truncated
        && let Err(err) = std::str::from_utf8(buf)
        && err.error_len().is_none()
    {
        buf.truncate(err.valid_up_to());
    }
    std::str::from_utf8(buf).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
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
        let (content, display_truncated, dropped) =
            truncate_display_text(&read.raw_text, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
        let truncated = display_truncated || read.single_line_truncated;
        let shown_lines = read.collected.saturating_sub(dropped.unwrap_or(0));
        let omitted = read.total_lines.saturating_sub(start_idx + shown_lines);
        display = display.with_block(DisplayBlock::Code {
            lang: lang_from_path(path),
            title: None,
            start_line: Some(start_line),
            content,
            truncated,
            omitted_lines: (truncated && omitted > 0).then_some(omitted),
        });
    }
    display
}

async fn sniff_binary_prefix(
    file: &mut tokio::fs::File,
    display_path: &str,
) -> Result<Vec<u8>, ToolError> {
    let mut buf = vec![0u8; BINARY_SNIFF_BYTES];
    let mut len = 0usize;

    while len < BINARY_SNIFF_BYTES {
        let read = file
            .read(&mut buf[len..])
            .await
            .map_err(|err| ToolError::path_io(display_path, err))?;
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
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::test_support::{format_snapshot_matrix, format_tool_error, format_tool_output};

    #[tokio::test]
    async fn failed_utf8_read_does_not_authorize_overwrite() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("invalid.txt");
        fs::write(&file, [0xff_u8, 0xfe, b'\n']).expect("write invalid utf8");

        let ctx = ToolContext::new(dir.path());
        let err = execute(&ctx, json!({ "path": "invalid.txt" }))
            .await
            .expect_err("invalid utf8 must fail");
        assert!(matches!(err, ToolError::PathIo { ref path, .. } if path == "invalid.txt"));

        let write_err =
            crate::write::execute(&ctx, json!({ "path": "invalid.txt", "content": "new" }))
                .await
                .expect_err("failed read must not authorize overwrite");
        assert!(
            matches!(write_err, ToolError::PreconditionFailed(msg) if msg.contains("must be read"))
        );
    }

    #[tokio::test]
    async fn cancelled_read_does_not_authorize_overwrite() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("notes");
        fs::write(&file, "original").expect("write original");
        let ctx = ToolContext::new(dir.path());
        let cancel = CancellationToken::new();
        cancel.cancel();
        let cancelled = ctx.clone().with_cancel(cancel);

        _ = execute(&cancelled, json!({ "path": "notes" })).await;
        let err = crate::write::execute(&ctx, json!({ "path": "notes", "content": "new" }))
            .await
            .expect_err("cancelled read must not authorize overwrite");

        assert!(matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("must be read")));
        assert_eq!(fs::read_to_string(file).expect("read file"), "original");
    }

    #[tokio::test]
    async fn read_rejects_fifo_without_blocking() {
        let dir = tempdir().expect("tempdir");
        let fifo = dir.path().join("pipe.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");

        let ctx = ToolContext::new(dir.path());
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            execute(&ctx, json!({ "path": "pipe.fifo" })),
        )
        .await
        .expect("reading a FIFO must not hang");
        let err = result.expect_err("FIFO must be rejected");
        assert!(
            matches!(err, ToolError::PreconditionFailed(msg) if msg.contains("not a regular file"))
        );
    }

    #[tokio::test]
    async fn read_strips_utf8_bom() {
        let dir = tempdir().expect("tempdir");
        let bom_file = dir.path().join("bom.txt");
        fs::write(&bom_file, "\u{FEFF}first\nsecond\n").expect("write bom");

        let ctx = ToolContext::new(dir.path());
        let out = execute(&ctx, json!({ "path": "bom.txt" }))
            .await
            .expect("read bom");
        assert_eq!(out.content, "1\tfirst\n2\tsecond");
    }

    #[tokio::test]
    async fn read_truncates_large_files_and_oversized_lines() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("big.txt"),
            format!("{}\n", "x".repeat(100)).repeat(1000),
        )
        .expect("write big");
        let long_line = "a".repeat(MAX_OUTPUT_BYTES + 128);
        fs::write(dir.path().join("long.txt"), format!("{long_line}\nsecond")).expect("write long");

        let ctx = ToolContext::new(dir.path());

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
    }

    #[tokio::test]
    async fn read_caps_buffer_for_giant_single_line_and_reports_out_of_range_offset() {
        let dir = tempdir().expect("tempdir");
        let giant_line = format!("{}\nnext\n", "z".repeat(MAX_OUTPUT_BYTES * 8));
        fs::write(dir.path().join("giant.txt"), giant_line).expect("write giant");

        let mut buf = Vec::new();
        let mut cursor = Cursor::new("é".repeat(MAX_OUTPUT_BYTES).into_bytes());
        let truncated = read_line_capped(&mut cursor, &mut buf, LINE_READ_CAP_BYTES)
            .await
            .expect("capped read")
            .expect("non-empty line");
        assert!(truncated);
        assert!(buf.len() <= LINE_READ_CAP_BYTES);
        assert!(decode_line_utf8(&mut buf, truncated).is_ok());

        let ctx = ToolContext::new(dir.path());
        let out = execute(&ctx, json!({ "path": "giant.txt" }))
            .await
            .expect("read giant");
        assert!(out.content.contains(TRUNCATION_NOTICE));
        assert!(
            out.content
                .ends_with("\n[Showing lines 1-1 of 2. Use offset=2 to continue.]")
        );

        let beyond = execute(&ctx, json!({ "path": "giant.txt", "offset": 10 }))
            .await
            .expect("offset beyond eof");
        assert_eq!(beyond.content, "[offset 10 exceeds file length (2 lines)]");
    }

    #[tokio::test]
    async fn read_rejects_invalid_args() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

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
    async fn read_missing_path_returns_path_io_error() {
        let dir = tempdir().expect("tempdir");
        let ctx = ToolContext::new(dir.path());

        let err = execute(&ctx, json!({ "path": "missing/file.rs" }))
            .await
            .expect_err("missing path must fail");

        assert!(
            matches!(
                &err,
                ToolError::PathIo { path, source }
                    if path == "missing/file.rs" && source.kind() == io::ErrorKind::NotFound
            ),
            "unexpected error: {err:?}"
        );
        let rendered = err.to_string();
        assert!(
            rendered.starts_with("I/O error: missing/file.rs: "),
            "rendered={rendered:?}"
        );
    }

    #[tokio::test]
    async fn read_contract_snapshot() {
        let dir = tempdir().expect("tempdir");
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::write(
            src_dir.join("sample.rs"),
            indoc! {r#"
                fn greet(name: &str) -> String {
                    let prefix = "hello";
                    format!("{prefix}, {name}!")
                }
            "#},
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
