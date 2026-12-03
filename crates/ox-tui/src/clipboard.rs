//! Borderless clipboard copy via OSC 52 escape sequences.

use std::env;
use std::io::{self, Write};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

/// Raw payload size threshold (75 KiB) above which some terminals truncate OSC 52 writes.
pub const OSC52_LARGE_PAYLOAD_BYTES: usize = 75 * 1024;

/// Terminal multiplexer wrapping mode for OSC 52 passthrough.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalMultiplexer {
    /// Direct terminal output with no multiplexer wrapper.
    None,
    /// Running inside `tmux` (`$TMUX` is set).
    Tmux,
    /// Running inside GNU `screen` (`$STY` is set).
    Screen,
}

/// Summary of an OSC 52 clipboard write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopySummary {
    /// Number of lines in the copied text.
    pub lines: usize,
    /// Byte length of the copied text.
    pub bytes: usize,
    /// Whether the raw payload exceeds [`OSC52_LARGE_PAYLOAD_BYTES`].
    pub exceeds_limit: bool,
}

/// Detects the active terminal multiplexer from the process environment.
#[must_use]
pub fn detect_multiplexer() -> TerminalMultiplexer {
    let tmux = env::var("TMUX").ok();
    let sty = env::var("STY").ok();
    detect_multiplexer_from(tmux.as_deref(), sty.as_deref())
}

/// Detects the active terminal multiplexer from explicit `TMUX` and `STY` values.
#[must_use]
pub fn detect_multiplexer_from(tmux: Option<&str>, sty: Option<&str>) -> TerminalMultiplexer {
    if tmux.is_some_and(|val| !val.is_empty()) {
        return TerminalMultiplexer::Tmux;
    }
    if sty.is_some_and(|val| !val.is_empty()) {
        return TerminalMultiplexer::Screen;
    }
    TerminalMultiplexer::None
}

/// Encodes `text` as an OSC 52 escape sequence for the current terminal environment.
#[must_use]
pub fn format_osc52(text: &str) -> String {
    format_osc52_for(text, detect_multiplexer())
}

/// Encodes `text` as an OSC 52 escape sequence for the given `multiplexer`.
#[must_use]
pub fn format_osc52_for(text: &str, multiplexer: TerminalMultiplexer) -> String {
    let encoded = STANDARD.encode(text.as_bytes());
    match multiplexer {
        TerminalMultiplexer::None => format!("\x1b]52;c;{encoded}\x07"),
        TerminalMultiplexer::Tmux => {
            format!(concat!("\x1bP", "tmux;\x1b\x1b]52;c;{}\x07\x1b\\"), encoded)
        }
        TerminalMultiplexer::Screen => format!("\x1bP\x1b]52;c;{encoded}\x07\x1b\\"),
    }
}

/// Writes an OSC 52 clipboard sequence for `text` to `writer` and flushes it.
pub fn copy_to_clipboard<W: Write>(writer: &mut W, text: &str) -> io::Result<CopySummary> {
    let sequence = format_osc52(text);
    writer.write_all(sequence.as_bytes())?;
    writer.flush()?;

    let (lines, bytes) = crate::transcript::text_line_and_byte_counts(text);

    Ok(CopySummary {
        lines,
        bytes,
        exceeds_limit: bytes > OSC52_LARGE_PAYLOAD_BYTES,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_multiplexer_handles_plain_tmux_and_screen() {
        assert_eq!(
            detect_multiplexer_from(None, None),
            TerminalMultiplexer::None
        );
        assert_eq!(
            detect_multiplexer_from(Some(""), Some("")),
            TerminalMultiplexer::None
        );
        assert_eq!(
            detect_multiplexer_from(
                Some("/tmp/tmux-1000/default,123,0"),
                Some("1234.pts-0.host")
            ),
            TerminalMultiplexer::Tmux
        );
        assert_eq!(
            detect_multiplexer_from(Some(""), Some("1234.pts-0.host")),
            TerminalMultiplexer::Screen
        );
        assert_eq!(
            detect_multiplexer_from(None, Some("1234.pts-0.host")),
            TerminalMultiplexer::Screen
        );
    }

    #[test]
    fn format_osc52_plain() {
        let seq = format_osc52_for("hello", TerminalMultiplexer::None);
        assert_eq!(seq, "\x1b]52;c;aGVsbG8=\x07");
    }

    #[test]
    fn format_osc52_tmux_passthrough() {
        let seq = format_osc52_for("hello", TerminalMultiplexer::Tmux);
        assert_eq!(
            seq,
            concat!("\x1bP", "tmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\")
        );
    }

    #[test]
    fn format_osc52_screen_passthrough() {
        let seq = format_osc52_for("hello", TerminalMultiplexer::Screen);
        assert_eq!(seq, "\x1bP\x1b]52;c;aGVsbG8=\x07\x1b\\");
    }

    #[test]
    fn copy_to_clipboard_writes_and_summarizes() {
        let mut buf = Vec::new();
        let text = "line 1\nline 2";
        let summary = copy_to_clipboard(&mut buf, text).expect("write to vec");
        assert_eq!(summary.lines, 2);
        assert_eq!(summary.bytes, 13);
        assert!(!summary.exceeds_limit);
        let written = String::from_utf8(buf).expect("valid utf8");
        let expected_encoded = STANDARD.encode(text.as_bytes());
        assert!(written.contains(&format!("]52;c;{expected_encoded}\x07")));
    }

    #[test]
    fn copy_to_clipboard_flags_large_payload() {
        let mut buf = Vec::new();
        let payload = "a".repeat(OSC52_LARGE_PAYLOAD_BYTES + 1);
        let summary = copy_to_clipboard(&mut buf, &payload).expect("write to vec");
        assert_eq!(summary.lines, 1);
        assert_eq!(summary.bytes, OSC52_LARGE_PAYLOAD_BYTES + 1);
        assert!(summary.exceeds_limit);
    }

    #[test]
    fn copy_to_clipboard_handles_empty_input() {
        assert_eq!(
            format_osc52_for("", TerminalMultiplexer::None),
            "\x1b]52;c;\x07"
        );
        let mut buf = Vec::new();
        let summary = copy_to_clipboard(&mut buf, "").expect("write to vec");
        assert_eq!(
            summary,
            CopySummary {
                lines: 0,
                bytes: 0,
                exceeds_limit: false,
            }
        );
        let written = String::from_utf8(buf).expect("valid utf8");
        assert!(written.contains("]52;c;\x07"));
    }
}
