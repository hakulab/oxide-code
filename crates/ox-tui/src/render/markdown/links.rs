//! Hyperlink extraction, autolink detection, and OSC 8 formatting.

use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use ratatui::style::Style;
use ratatui::text::Span;

use super::parser_options;
use crate::style::theme::Theme;

/// A parsed hyperlink extracted from Markdown text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hyperlink {
    /// Visible label shown to the reader.
    pub label: String,
    /// Target URL or reference destination.
    pub url: String,
}

/// Wraps `label` in an OSC 8 terminal hyperlink escape sequence pointing to `url`.
///
/// Intended for non-Ratatui stdout renderers. Do not pass the returned string into Ratatui [`Span`]
/// buffers, which measure raw escape bytes as visible columns.
pub fn format_osc8(url: &str, label: &str) -> String {
    format!("\x1b]8;;{url}\x1b\\{label}\x1b]8;;\x1b\\")
}

/// Extracts Markdown links, bare URLs, and GitHub-style `owner/repo#123` references from `text`.
///
/// Skips fenced code blocks, indented code blocks, and inline code spans.
pub fn extract_links(text: &str) -> Vec<Hyperlink> {
    let mut links = Vec::new();
    let mut in_code_block = false;
    let mut active_link: Option<(String, String)> = None;

    for event in Parser::new_ext(text, parser_options()) {
        match event {
            Event::Start(Tag::CodeBlock(_)) => in_code_block = true,

            Event::End(TagEnd::CodeBlock) => in_code_block = false,

            Event::Code(code) if !in_code_block => {
                if let Some((label, _)) = active_link.as_mut() {
                    label.push_str(&code);
                }
            }

            Event::Start(Tag::Link { dest_url, .. }) if !in_code_block => {
                active_link = Some((String::new(), dest_url.into_string()));
            }

            Event::End(TagEnd::Link) => {
                if let Some((label, url)) = active_link.take()
                    && !label.is_empty()
                    && !url.is_empty()
                {
                    links.push(Hyperlink { label, url });
                }
            }

            Event::Text(content) if !in_code_block => {
                if let Some((label, _)) = active_link.as_mut() {
                    label.push_str(&content);
                } else {
                    extract_autolinks(&content, &mut links);
                }
            }

            Event::SoftBreak | Event::HardBreak if !in_code_block => {
                if let Some((label, _)) = active_link.as_mut() {
                    label.push(' ');
                }
            }

            _ => {}
        }
    }

    links
}

enum AutolinkKind<'a> {
    BareUrl(&'a str),
    IssueRef {
        owner: &'a str,
        repo: &'a str,
        number: &'a str,
    },
}

struct AutolinkMatch<'a> {
    start: usize,
    end: usize,
    label: &'a str,
    kind: AutolinkKind<'a>,
}

impl AutolinkMatch<'_> {
    fn into_url(self) -> String {
        match self.kind {
            AutolinkKind::BareUrl(url) => url.to_owned(),
            AutolinkKind::IssueRef {
                owner,
                repo,
                number,
            } => format!("https://github.com/{owner}/{repo}/issues/{number}"),
        }
    }
}

fn extract_autolinks(text: &str, out: &mut Vec<Hyperlink>) {
    let mut rest = text;
    while let Some(m) = next_autolink(rest) {
        let end = m.end;
        out.push(Hyperlink {
            label: m.label.to_owned(),
            url: m.into_url(),
        });
        rest = &rest[end..];
    }
}

pub(super) fn push_autolinked_spans(
    text: &str,
    base: Style,
    theme: &Theme,
    out: &mut Vec<Span<'static>>,
) {
    let mut rest = text;
    while !rest.is_empty() {
        let Some(m) = next_autolink(rest) else {
            out.push(Span::styled(rest.to_owned(), base));
            break;
        };
        if m.start > 0 {
            out.push(Span::styled(rest[..m.start].to_owned(), base));
        }
        out.push(Span::styled(
            m.label.to_owned(),
            base.patch(theme.markdown.link),
        ));
        rest = &rest[m.end..];
    }
}

fn next_autolink(s: &str) -> Option<AutolinkMatch<'_>> {
    [find_next_bare_url(s), find_next_issue_ref(s)]
        .into_iter()
        .flatten()
        .min_by_key(|m| m.start)
}

fn find_next_bare_url(s: &str) -> Option<AutolinkMatch<'_>> {
    const SCHEMES: [&str; 3] = ["https://", "http://", "file://"];
    let mut offset = 0;
    while offset < s.len() {
        let mut best: Option<(usize, usize)> = None;
        for scheme in SCHEMES {
            if let Some(rel_pos) = s[offset..].find(scheme) {
                let pos = offset + rel_pos;
                if best.is_none_or(|(best_pos, _)| pos < best_pos) {
                    best = Some((pos, scheme.len()));
                }
            }
        }
        let (start, scheme_len) = best?;
        let tail = &s[start..];
        let raw_end = tail
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>'))
            .unwrap_or(tail.len());
        let raw = &tail[..raw_end];
        let trimmed = raw.trim_end_matches(|ch: char| {
            matches!(
                ch,
                '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '\'' | '"'
            )
        });
        if trimmed.len() <= scheme_len {
            offset = start + raw_end;
            continue;
        }
        return Some(AutolinkMatch {
            start,
            end: start + trimmed.len(),
            label: trimmed,
            kind: AutolinkKind::BareUrl(trimmed),
        });
    }
    None
}

fn find_next_issue_ref(s: &str) -> Option<AutolinkMatch<'_>> {
    let bytes = s.as_bytes();
    let mut offset = 0;
    while let Some(rel_hash) = s[offset..].find('#') {
        let hash = offset + rel_hash;
        offset = hash + 1;

        let digits_end = bytes[hash + 1..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digits_end == 0 {
            continue;
        }
        let end = hash + 1 + digits_end;
        if end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            continue;
        }

        let mut repo_start = hash;
        while repo_start > 0 && is_repo_ident_byte(bytes[repo_start - 1]) {
            repo_start -= 1;
        }
        if repo_start == hash || repo_start == 0 || bytes[repo_start - 1] != b'/' {
            continue;
        }
        let slash = repo_start - 1;

        let mut owner_start = slash;
        while owner_start > 0 && is_repo_ident_byte(bytes[owner_start - 1]) {
            owner_start -= 1;
        }
        if owner_start == slash {
            continue;
        }
        if owner_start > 0 {
            let prev = bytes[owner_start - 1];
            if !prev.is_ascii_whitespace()
                && !matches!(prev, b'(' | b'[' | b'{' | b',' | b':' | b'\'' | b'"')
            {
                continue;
            }
        }

        let owner = &s[owner_start..slash];
        let repo = &s[repo_start..hash];
        let number = &s[hash + 1..end];
        if owner.starts_with('.') || owner.ends_with('.') || repo.starts_with('.') {
            continue;
        }

        return Some(AutolinkMatch {
            start: owner_start,
            end,
            label: &s[owner_start..end],
            kind: AutolinkKind::IssueRef {
                owner,
                repo,
                number,
            },
        });
    }
    None
}

const fn is_repo_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::{Hyperlink, extract_links, format_osc8};

    #[test]
    fn format_osc8_wraps_label_with_escape_sequence() {
        assert_eq!(
            format_osc8("https://example.com", "Example"),
            "\x1b]8;;https://example.com\x1b\\Example\x1b]8;;\x1b\\"
        );
    }

    #[test]
    fn extract_links_handles_http_file_punctuation_and_rejects_malformed_inputs() {
        let md = indoc! {"
            Visit http://example.com/a, (file:///tmp/notes.md), and [ok](https://example.com/ok).
            Ignore https:// and http://. and [empty]() and [bad](a b).
            Use https:// prefix, e.g. https://example.com/after-bare-scheme.
            Reject foo/bar#123abc foo/#123 /bar#123 bad!owner/repo#123 .owner/repo#123 owner/.repo#123.
            Accept (owner/repo#42) at boundary."
        };

        let extracted = extract_links(md);
        assert_eq!(
            extracted,
            vec![
                Hyperlink {
                    label: "http://example.com/a".into(),
                    url: "http://example.com/a".into(),
                },
                Hyperlink {
                    label: "file:///tmp/notes.md".into(),
                    url: "file:///tmp/notes.md".into(),
                },
                Hyperlink {
                    label: "ok".into(),
                    url: "https://example.com/ok".into(),
                },
                Hyperlink {
                    label: "https://example.com/after-bare-scheme".into(),
                    url: "https://example.com/after-bare-scheme".into(),
                },
                Hyperlink {
                    label: "owner/repo#42".into(),
                    url: "https://github.com/owner/repo/issues/42".into(),
                },
            ]
        );
    }

    #[test]
    fn extract_links_finds_links_inside_bold_spans() {
        let extracted = extract_links("See **[docs](https://example.com)** for details.");
        assert_eq!(
            extracted,
            vec![Hyperlink {
                label: "docs".into(),
                url: "https://example.com".into(),
            }]
        );
    }

    #[test]
    fn extract_links_preserves_inline_code_labels() {
        let extracted =
            extract_links("Run [`cargo test`](https://example.com/test) and `ignored`.");
        assert_eq!(
            extracted,
            vec![Hyperlink {
                label: "cargo test".into(),
                url: "https://example.com/test".into(),
            }]
        );
    }
}
