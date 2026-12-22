//! Terminal user interface for `oxide-code`.

mod app;
mod clipboard;
mod diff;
mod doctor;
mod hints;
mod input;
mod notices;
mod permissions;
mod render;
mod runner;
mod style;
#[cfg(test)]
pub(crate) mod test_support;
mod transcript;

use std::borrow::Cow;
use std::iter::Peekable;
use std::str::Chars;

use unicode_width::UnicodeWidthStr as _;

pub use app::{App, ModePolicySummary};
pub use doctor::{DoctorCheck, DoctorCheckStatus, DoctorReport, DoctorRunner};
pub use hints::{HintStore, sanitize_plugin_hint_text};
pub use input::keymap::{Keymap, parse_keybindings_table};
pub use permissions::{PermissionRequestReceiver, permission_channel};
pub use render::statusline::StatusLineConfig;
pub use runner::{
    PluginReloadOutcome, PluginReloader, PreparedPlugins, SinglePluginReloadOutcome,
    restore_terminal_on_panic, run_tui,
};
pub use style::config::{
    TuiConfig, load_builtin_tui_preset, load_tui_preset_file, resolve_tui_config,
};
pub use style::theme::{Theme, default_themes_dir};

/// Internal types and render entry points exposed only for `ox-tui-previews` and Criterion
/// benchmarks.
#[doc(hidden)]
pub mod preview_support {
    pub use crate::app::PendingAttachment;
    pub use crate::diff::{DiffFile, DiffFileStatus, DiffScope, DiffSnapshot};
    pub use crate::hints::HintContext;
    pub use crate::input::overlay::Overlay;
    pub use crate::input::trigger::{ActiveTrigger, TriggerCandidate};
    pub use crate::notices::{Notice, NoticeAction, NoticeSeverity};
    pub use crate::render::markdown::{
        MarkdownCache, MarkdownOptions, render_markdown, render_markdown_incremental,
    };
    pub use crate::render::plugin_view_types::CachedPluginView;
    pub use crate::render::statusline::{StatusLineInput, parse_ansi_lines, render_statusline};
    pub use crate::render::ui::render;
}

pub(crate) const fn pluralize<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

/// Consumes the remainder of an ANSI escape sequence immediately after `'\x1b'`.
pub(crate) fn skip_ansi_escape(chars: &mut Peekable<Chars<'_>>) {
    match chars.peek().copied() {
        // CSI sequence: ESC '[' parameter / intermediate bytes until 0x40..=0x7E
        Some('[') => {
            _ = chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        }
        // OSC sequence: ESC ']' payload terminated by BEL or ST (ESC '\')
        Some(']') => {
            _ = chars.next();
            let mut prev_esc = false;
            for next in chars.by_ref() {
                if next == '\x07' || (prev_esc && next == '\\') {
                    break;
                }
                prev_esc = next == '\x1b';
            }
        }
        // DCS / SOS / PM / APC string sequences: ESC P / X / ^ / _ terminated by ST (ESC '\')
        Some('P' | 'X' | '^' | '_') => {
            _ = chars.next();
            let mut prev_esc = false;
            for next in chars.by_ref() {
                if prev_esc && next == '\\' {
                    break;
                }
                prev_esc = next == '\x1b';
            }
        }
        // Character set designation: ESC ( / ) / * / + followed by one byte
        Some('(' | ')' | '*' | '+') => {
            _ = chars.next();
            _ = chars.next();
        }
        // Standard two-byte escape sequence
        Some(_) => {
            _ = chars.next();
        }
        None => {}
    }
}

pub(crate) fn expand_tabs(line: &str) -> Cow<'_, str> {
    if line.contains('\t') {
        Cow::Owned(line.replace('\t', "    "))
    } else {
        Cow::Borrowed(line)
    }
}

/// Strips ANSI escape sequences and C0/C1 control characters (preserving `'\t'`).
pub(crate) fn strip_ansi_and_controls(line: &str) -> Cow<'_, str> {
    strip_ansi_and_controls_where(line, |ch| ch == '\t')
}

/// Strips ANSI escape sequences and C0/C1 control characters (preserving `'\n'`, `'\r'`, and `'\t'`).
pub(crate) fn strip_ansi_and_controls_multiline(text: &str) -> Cow<'_, str> {
    strip_ansi_and_controls_where(text, |ch| matches!(ch, '\n' | '\r' | '\t'))
}

fn strip_ansi_and_controls_where(text: &str, keep_control: impl Fn(char) -> bool) -> Cow<'_, str> {
    if text.chars().all(|c| !c.is_control() || keep_control(c)) {
        return Cow::Borrowed(text);
    }

    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            skip_ansi_escape(&mut chars);
            continue;
        }
        if !ch.is_control() || keep_control(ch) {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// Strips ANSI escape sequences and control characters, expanding tabs to four spaces.
pub(crate) fn sanitize_body_line(line: &str) -> Cow<'_, str> {
    match strip_ansi_and_controls(line) {
        Cow::Borrowed(clean) => expand_tabs(clean),
        Cow::Owned(clean) => {
            if clean.contains('\t') {
                Cow::Owned(clean.replace('\t', "    "))
            } else {
                Cow::Owned(clean)
            }
        }
    }
}

/// Returns `true` if `raw` contains any printable, non-whitespace character after stripping ANSI
/// escape sequences.
#[must_use]
pub(crate) fn has_visible_text(raw: &str) -> bool {
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            skip_ansi_escape(&mut chars);
            continue;
        }
        if !ch.is_whitespace() && !ch.is_control() {
            return true;
        }
    }
    false
}

/// Strips ANSI escape sequences and control characters and collapses runs of whitespace into single
/// spaces. Returns `None` if no visible text remains.
#[must_use]
pub(crate) fn sanitize_single_line_text(raw: &str) -> Option<String> {
    sanitize_single_line_inner(raw, None).map(|(text, _)| text)
}

/// Bounded variant of [`sanitize_single_line_text`] that stops once display width exceeds
/// `max_width`, returning `(sanitized_prefix, exceeded)`.
#[must_use]
pub(crate) fn sanitize_single_line_bounded(raw: &str, max_width: usize) -> Option<(String, bool)> {
    sanitize_single_line_inner(raw, Some(max_width))
}

fn sanitize_single_line_inner(raw: &str, max_width: Option<usize>) -> Option<(String, bool)> {
    if max_width == Some(0) {
        return has_visible_text(raw).then(|| (String::new(), true));
    }

    let cap = match max_width {
        Some(w) => raw.len().min(w.saturating_mul(4).saturating_add(16)),
        None => raw.len(),
    };
    let mut out = String::with_capacity(cap);
    let mut chars = raw.chars().peekable();
    let mut pending_space = false;
    let mut width = 0usize;
    let mut ascii_only = true;

    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            skip_ansi_escape(&mut chars);
            continue;
        }

        if ch.is_whitespace() {
            pending_space = !out.is_empty();
        } else if !ch.is_control() {
            let had_space = pending_space;
            if had_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);

            if let Some(limit) = max_width {
                if ascii_only && ch.is_ascii() {
                    width += usize::from(had_space) + 1;
                } else {
                    ascii_only = false;
                    width = out.width();
                }
                if width > limit {
                    return Some((out, true));
                }
            }
        }
    }

    (!out.is_empty()).then_some((out, false))
}

#[cfg(test)]
mod tests {
    use unicode_width::UnicodeWidthStr as _;

    use super::{
        has_visible_text, sanitize_body_line, sanitize_single_line_bounded,
        sanitize_single_line_text, strip_ansi_and_controls,
    };

    #[test]
    fn strip_ansi_and_controls_consumes_dcs_sos_pm_apc_strings_until_st() {
        let cases = [
            ("dcs", "a\x1bP+q544e\x1b\\b", "ab"),
            (
                "sos",
                concat!("a\x1bX", "ignored\x07still-ignored\x1b\\b"),
                "ab",
            ),
            ("pm", "a\x1b^privacy payload\x1b\\b", "ab"),
            ("apc", "a\x1b_Gi=1,a=d;payload\x1b\\b", "ab"),
            (
                "unterminated apc",
                "before\x1b_unterminated payload",
                "before",
            ),
        ];

        for (label, input, expected) in cases {
            assert_eq!(strip_ansi_and_controls(input), expected, "{label}");
            assert_eq!(sanitize_body_line(input), expected, "{label}");
        }
    }

    #[test]
    fn has_visible_text_ignores_ansi_escapes_controls_and_whitespace() {
        let cases = [
            ("plain text", "hello", true),
            ("ansi wrapped text", "\x1b[31mhi\x1b[0m", true),
            ("osc around text", "\x1b]0;title\x07ok", true),
            ("dcs around text", "\x1bP+q544e\x1b\\ok", true),
            ("apc around text", "\x1b_Gi=1;payload\x1b\\ok", true),
            ("cjk", "  日本語  ", true),
            ("vs16 emoji", "  ⚠️  ", true),
            ("empty", "", false),
            ("whitespace only", " \t\r\n ", false),
            ("controls only", "\x00\x07\x08\x7f", false),
            ("csi only", "\x1b[31m\x1b[0m", false),
            ("osc bel only", "\x1b]0;title\x07", false),
            ("osc st only", "\x1b]0;title\x1b\\", false),
            ("dcs only", "\x1bP+q544e\x1b\\", false),
            ("apc only", "\x1b_Gi=1,a=d;payload\x1b\\", false),
            (
                "combined ansi controls and whitespace",
                "\x1b[31m \t\x1b]0;t\x07\x07\x1bP+q\x1b\\\x1b_apc\x1b\\\r\n\x1b[0m",
                false,
            ),
        ];

        for (label, input, expected) in cases {
            assert_eq!(has_visible_text(input), expected, "{label}");
        }
    }

    #[test]
    fn sanitize_single_line_text_strips_ansi_controls_and_collapses_whitespace() {
        let cases = [
            ("plain text", "hello world", Some("hello world")),
            (
                "whitespace collapsing",
                "  hello\t\n  world \r\n ",
                Some("hello world"),
            ),
            (
                "csi and osc bel",
                concat!("\x1b[31m", "red\x1b[0m \t \x1b]0;title\x07text"),
                Some("red text"),
            ),
            (
                "osc st hyperlink",
                "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\",
                Some("link"),
            ),
            (
                "dcs apc and controls",
                "a\x1bP+q544e\x1b\\  \x1b_Gi=1\x1b\\b\x07\x08c",
                Some("a bc"),
            ),
            (
                "cjk and vs16",
                "  日本語\t⚠️\nalert ",
                Some("日本語 ⚠️ alert"),
            ),
            ("empty", "", None),
            ("whitespace only", "   \t\r\n  ", None),
            ("controls only", "\x00\x07\x08\x7f", None),
            ("csi only", "\x1b[31m\x1b[0m", None),
            (
                "ansi and whitespace only",
                "\x1b]0;title\x07 \x1bP+q\x1b\\\x1b_apc\x1b\\\n",
                None,
            ),
        ];

        for (label, input, expected) in cases {
            assert_eq!(
                sanitize_single_line_text(input).as_deref(),
                expected,
                "{label}"
            );
        }
    }

    #[test]
    fn sanitize_single_line_bounded_handles_exact_fit_zero_width_and_boundaries() {
        let exact_cases = [
            ("exact ascii fit", "hello", 5, Some(("hello", false))),
            (
                "ansi and collapsed spaces under bound",
                " \x1b[31mhi\tthere\x1b[0m ",
                10,
                Some(("hi there", false)),
            ),
            (
                "trailing whitespace at exact bound",
                "hello   \t\n",
                5,
                Some(("hello", false)),
            ),
            (
                "trailing ansi and whitespace at exact bound",
                "hello\x1b[0m   ",
                5,
                Some(("hello", false)),
            ),
            ("cjk exact fit", "你好", 4, Some(("你好", false))),
            (
                "cjk trailing whitespace at exact bound",
                "你好  \t",
                4,
                Some(("你好", false)),
            ),
            ("vs16 exact fit", "⚠️", 2, Some(("⚠️", false))),
            (
                "vs16 trailing whitespace at exact bound",
                "⚠️  ",
                2,
                Some(("⚠️", false)),
            ),
            ("ascii plus vs16 exact fit", "a⚠️", 3, Some(("a⚠️", false))),
            ("zero width visible", "hello", 0, Some(("", true))),
            (
                "zero width visible after ansi",
                "\x1b[31m a\x1b[0m",
                0,
                Some(("", true)),
            ),
            ("zero width empty", "", 0, None),
            ("zero width whitespace only", "  \t\n", 0, None),
            (
                "zero width ansi only",
                "\x1b[31m\x1b]0;t\x07\x1bP+q\x1b\\\x1b_a\x1b\\",
                0,
                None,
            ),
            ("ascii exceeded", "abcdef", 4, Some(("abcde", true))),
            ("space causes exceed", "a  b", 1, Some(("a b", true))),
            ("cjk exceeded mid-char", "你好", 3, Some(("你好", true))),
            (
                "cjk exceeded stops early",
                "你好世界",
                4,
                Some(("你好世", true)),
            ),
            ("vs16 exceeded at width 1", "⚠️", 1, Some(("⚠️", true))),
            (
                "ascii plus vs16 exceeded at width 2",
                "a⚠️",
                2,
                Some(("a⚠️", true)),
            ),
            (
                "ascii plus vs16 plus char exceeded",
                "a⚠️b",
                3,
                Some(("a⚠️b", true)),
            ),
        ];

        for (label, input, max_width, expected) in exact_cases {
            let actual = sanitize_single_line_bounded(input, max_width);
            let expected = expected.map(|(text, exceeded)| (text.to_owned(), exceeded));
            assert_eq!(actual, expected, "{label}");
            if let Some((ref text, exceeded)) = actual
                && max_width > 0
            {
                let text_w = text.width();
                if exceeded {
                    assert!(
                        text_w > max_width,
                        "{label}: expected exceeded width > {max_width}, got {text_w} ({text:?})"
                    );
                } else {
                    assert!(
                        text_w <= max_width,
                        "{label}: expected non-exceeded width <= {max_width}, got {text_w} ({text:?})"
                    );
                }
            }
        }
    }

    #[test]
    fn sanitize_single_line_bounded_stops_early_on_large_input() {
        let large_input = "a".repeat(8192);
        let (prefix, exceeded) = sanitize_single_line_bounded(&large_input, 16)
            .expect("large input should yield bounded prefix");
        assert!(exceeded);
        assert_eq!(prefix, "a".repeat(17));
        let cap = prefix.capacity();
        assert!(
            cap <= 128,
            "bounded sanitizer should not allocate for entire 8KB input: cap={cap}"
        );
    }
}
