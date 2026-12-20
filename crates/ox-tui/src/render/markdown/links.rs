//! Autolink detection for bare URLs and `owner/repo#123` references.

use ratatui::style::Style;
use ratatui::text::Span;

use crate::style::theme::Theme;

struct AutolinkMatch<'a> {
    start: usize,
    end: usize,
    label: &'a str,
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
        if owner.starts_with('.') || owner.ends_with('.') || repo.starts_with('.') {
            continue;
        }

        return Some(AutolinkMatch {
            start: owner_start,
            end,
            label: &s[owner_start..end],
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
    use ratatui::style::{Modifier, Style};

    use super::push_autolinked_spans;
    use crate::render::markdown::{MarkdownOptions, render_markdown};
    use crate::style::theme::Theme;

    fn linked_labels(spans: &[ratatui::text::Span<'_>], theme: &Theme) -> Vec<String> {
        spans
            .iter()
            .filter(|s| {
                s.style.fg == theme.markdown.link.fg
                    && s.style.add_modifier.contains(Modifier::UNDERLINED)
            })
            .map(|s| s.content.to_string())
            .collect()
    }

    #[test]
    fn push_autolinked_spans_handles_http_file_punctuation_and_rejects_malformed_inputs() {
        let theme = Theme::default();
        let text = indoc! {"
            Visit http://example.com/a, (file:///tmp/notes.md).
            Ignore https:// and http://.
            Use https:// prefix, e.g. https://example.com/after-bare-scheme.
            Reject foo/bar#123abc foo/#123 /bar#123 bad!owner/repo#123 .owner/repo#123 owner/.repo#123.
            Accept (owner/repo#42) at boundary.
        "};

        let mut spans = Vec::new();
        push_autolinked_spans(text, Style::default(), &theme, &mut spans);

        assert_eq!(
            linked_labels(&spans, &theme),
            vec![
                "http://example.com/a",
                "file:///tmp/notes.md",
                "https://example.com/after-bare-scheme",
                "owner/repo#42",
            ]
        );
    }

    #[test]
    fn render_markdown_styles_links_inside_bold_and_skips_inline_code() {
        let theme = Theme::default();
        let bold = render_markdown(
            "See **[docs](https://example.com)** for details.",
            &MarkdownOptions::new(&theme),
        );
        assert_eq!(linked_labels(&bold[0].spans, &theme), vec!["docs"]);

        let inline_code = render_markdown(
            "Skip `https://ignored.example` and link https://example.com/ok.",
            &MarkdownOptions::new(&theme),
        );
        assert_eq!(
            linked_labels(&inline_code[0].spans, &theme),
            vec!["https://example.com/ok"]
        );
    }
}
