//! Universal tool output size cap and spill-to-disk helper for [`Agent`](super::Agent).

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::RunContext;
use crate::tools::ToolOutput;

/// Maximum byte length allowed in a tool result before capping and spilling to disk.
///
/// Leaves 64 KiB `ox-plugin-tools` outputs untouched without double-spilling.
pub(crate) const TOOL_OUTPUT_MAX_BYTES: usize = 68 * 1024;

/// Maximum line count allowed in a tool result before capping and spilling to disk.
pub(crate) const TOOL_OUTPUT_MAX_LINES: usize = 2_500;

const PREVIEW_HEAD_BYTES: usize = 8 * 1024;
const PREVIEW_TAIL_BYTES: usize = 8 * 1024;
const MAX_SEGMENT_LEN: usize = 64;

static SPILL_SEQ: AtomicU64 = AtomicU64::new(1);

/// Caps oversized [`ToolOutput::content`] in place while leaving [`ToolOutput::display`] untouched,
/// spilling the full text to a private file under XDG state storage when available.
pub(super) async fn cap_tool_output(
    ctx: &RunContext,
    tool_name: &str,
    call_id: &str,
    out: &mut ToolOutput,
) {
    let base_dir = ctx
        .runtime
        .tool_output_spill_root
        .clone()
        .or_else(default_spill_root);
    let session_id = ctx.session_id();
    cap_tool_output_in(base_dir, session_id.as_deref(), tool_name, call_id, out).await;
}

async fn cap_tool_output_in(
    base_dir: Option<PathBuf>,
    session_id: Option<&str>,
    tool_name: &str,
    call_id: &str,
    out: &mut ToolOutput,
) {
    let total_bytes = out.content.len();
    let total_lines = out.content.lines().count();
    if total_bytes <= TOOL_OUTPUT_MAX_BYTES && total_lines <= TOOL_OUTPUT_MAX_LINES {
        return;
    }

    let (head, tail) = {
        let (head, tail) = preview_slices(&out.content);
        (head.to_owned(), tail.to_owned())
    };
    let omitted_bytes = total_bytes.saturating_sub(head.len() + tail.len());
    let full_content = std::mem::take(&mut out.content);

    let spill_path = match base_dir {
        Some(dir) => {
            match spill_output_file(dir, session_id, tool_name, call_id, full_content).await {
                Ok(path) => Some(path),
                Err(err) => {
                    tracing::warn!(
                        tool = tool_name,
                        call_id,
                        error = %err,
                        "failed to spill oversized tool output to disk"
                    );
                    None
                }
            }
        }
        None => None,
    };

    let notice = match spill_path {
        Some(path) => {
            let display_path = path.display();
            format!(
                "[tool output truncated: {total_bytes} bytes, {total_lines} lines total, {omitted_bytes} bytes omitted. Full output saved to {display_path}]"
            )
        }
        None => format!(
            "[tool output truncated: {total_bytes} bytes, {total_lines} lines total, {omitted_bytes} bytes omitted. Full output could not be saved to disk]"
        ),
    };

    out.content = format!("{head}\n\n{notice}\n\n{tail}");
}

fn default_spill_root() -> Option<PathBuf> {
    ox_sys::xdg::state_home().map(|dir| dir.join("ox").join("tool-outputs"))
}

async fn spill_output_file(
    base_dir: PathBuf,
    session_id: Option<&str>,
    tool_name: &str,
    call_id: &str,
    content: String,
) -> io::Result<PathBuf> {
    let seq = SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let session_dir_name = session_id.map_or_else(
        || "ephemeral".to_owned(),
        |id| sanitize_segment(id, "ephemeral"),
    );
    let tool_seg = sanitize_segment(tool_name, "tool");
    let call_seg = sanitize_segment(call_id, "call");
    let filename = format!("{tool_seg}-{call_seg}-{pid}-{seq}.txt");

    tokio::task::spawn_blocking(move || {
        ox_sys::fs::ensure_private_dir(&base_dir)?;
        let session_dir = base_dir.join(session_dir_name);
        ox_sys::fs::ensure_private_dir(&session_dir)?;
        let path = session_dir.join(filename);
        ox_sys::fs::atomic_write_private(&path, content.as_bytes())?;
        Ok(path)
    })
    .await
    .map_err(|err| io::Error::other(format!("spill task failed: {err}")))?
}

fn preview_slices(content: &str) -> (&str, &str) {
    let len = content.len();
    let (raw_head_end, raw_tail_start) = if len <= PREVIEW_HEAD_BYTES + PREVIEW_TAIL_BYTES {
        (len / 3, (len * 2) / 3)
    } else {
        (PREVIEW_HEAD_BYTES, len - PREVIEW_TAIL_BYTES)
    };
    let head_end = content.floor_char_boundary(raw_head_end);
    let tail_start = content.ceil_char_boundary(raw_tail_start).max(head_end);
    (&content[..head_end], &content[tail_start..])
}

fn sanitize_segment(raw: &str, fallback: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .take(MAX_SEGMENT_LEN)
        .collect();
    let trimmed = sanitized.trim_matches('_');
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use serde_json::json;
    use tempfile::tempdir;

    use super::{
        PREVIEW_HEAD_BYTES, PREVIEW_TAIL_BYTES, TOOL_OUTPUT_MAX_BYTES, TOOL_OUTPUT_MAX_LINES,
        cap_tool_output_in, sanitize_segment,
    };
    use crate::tools::ToolOutput;

    #[tokio::test]
    async fn leaves_outputs_within_byte_and_line_limits_untouched() {
        let dir = tempdir().expect("create tempdir");
        let sixty_four_kib = "a".repeat(64 * 1024);
        let mut out = ToolOutput::ok(sixty_four_kib.clone());

        cap_tool_output_in(
            Some(dir.path().to_path_buf()),
            Some("session-1"),
            "bash",
            "c1",
            &mut out,
        )
        .await;

        assert_eq!(out.content, sixty_four_kib);
        assert!(fs::read_dir(dir.path()).expect("read dir").next().is_none());
    }

    #[tokio::test]
    async fn spills_byte_oversized_output_privately_and_preserves_display() {
        let dir = tempdir().expect("create tempdir");
        let original = format!(
            "HEAD_MARKER\n{}\nTAIL_MARKER",
            "x".repeat(TOOL_OUTPUT_MAX_BYTES + 4_096)
        );
        let display = json!({ "summary": "preserved" });
        let mut out = ToolOutput::ok(original.clone()).with_display(display.clone());

        cap_tool_output_in(
            Some(dir.path().to_path_buf()),
            Some("../session/1"),
            "mcp__server/tool",
            "call:99",
            &mut out,
        )
        .await;

        assert_eq!(out.display, Some(display));
        assert!(out.content.starts_with("HEAD_MARKER\n"));
        assert!(out.content.ends_with("\nTAIL_MARKER"));
        assert!(out.content.contains("[tool output truncated:"));
        assert!(out.content.contains("Full output saved to "));
        assert!(out.content.len() < original.len());

        let saved_path = out
            .content
            .split("Full output saved to ")
            .nth(1)
            .and_then(|rest| rest.split(']').next())
            .expect("extract spill path");
        assert_eq!(
            fs::read_to_string(saved_path).expect("read spill"),
            original
        );

        let file_mode = fs::metadata(saved_path)
            .expect("file metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);

        let session_dir = std::path::Path::new(saved_path)
            .parent()
            .expect("session dir");
        let dir_mode = fs::metadata(session_dir)
            .expect("dir metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert!(session_dir.starts_with(dir.path()));
    }

    #[tokio::test]
    async fn caps_short_multiline_output_without_overlapping_head_and_tail() {
        let dir = tempdir().expect("create tempdir");
        let mut original = String::new();
        for idx in 0..=TOOL_OUTPUT_MAX_LINES {
            _ = writeln!(original, "{idx}");
        }
        assert!(original.len() <= PREVIEW_HEAD_BYTES + PREVIEW_TAIL_BYTES);
        let mut out = ToolOutput::ok(original.clone());

        cap_tool_output_in(Some(dir.path().to_path_buf()), None, "grep", "c2", &mut out).await;

        assert!(out.content.contains("[tool output truncated:"));
        assert!(out.content.len() < original.len());
        assert!(out.content.starts_with("0\n1\n"));
        assert!(out.content.ends_with(&format!("{TOOL_OUTPUT_MAX_LINES}\n")));
    }

    #[tokio::test]
    async fn handles_multibyte_utf8_boundaries_safely() {
        let dir = tempdir().expect("create tempdir");
        let original = "🦀".repeat((TOOL_OUTPUT_MAX_BYTES / 4) + 256);
        let mut out = ToolOutput::ok(original.clone());

        cap_tool_output_in(
            Some(dir.path().to_path_buf()),
            Some("utf8"),
            "read",
            "c3",
            &mut out,
        )
        .await;

        assert!(out.content.starts_with('🦀'));
        assert!(out.content.ends_with('🦀'));
        assert!(out.content.contains("[tool output truncated:"));
    }

    #[tokio::test]
    async fn falls_back_to_capped_notice_when_spill_directory_fails() {
        let dir = tempdir().expect("create tempdir");
        let blocker = dir.path().join("not-a-dir");
        fs::write(&blocker, b"file").expect("write blocker");

        let original = "z".repeat(TOOL_OUTPUT_MAX_BYTES + 1_024);
        let mut out = ToolOutput::ok(original.clone());

        cap_tool_output_in(Some(blocker), Some("s"), "bash", "c4", &mut out).await;

        assert!(
            out.content
                .contains("Full output could not be saved to disk]")
        );
        assert!(out.content.len() < original.len());

        let mut no_root_out = ToolOutput::ok(original.clone());
        cap_tool_output_in(None, Some("s"), "bash", "c5", &mut no_root_out).await;
        assert!(
            no_root_out
                .content
                .contains("Full output could not be saved to disk]")
        );
        assert!(no_root_out.content.len() < original.len());
    }

    #[test]
    fn sanitize_segment_strips_path_traversal_and_special_chars() {
        assert_eq!(sanitize_segment("../a/b:c", "fallback"), "a_b_c");
        assert_eq!(sanitize_segment("///...", "fallback"), "fallback");
        assert_eq!(sanitize_segment("valid-id_1", "fallback"), "valid-id_1");
    }
}
