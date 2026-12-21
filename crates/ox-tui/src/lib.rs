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

#[cfg(test)]
mod tests {
    use super::{sanitize_body_line, strip_ansi_and_controls};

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
}
