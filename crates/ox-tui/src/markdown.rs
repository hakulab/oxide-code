//! Lightweight Markdown renderer for assistant transcript entries.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::Theme;

/// Renders a Markdown string into styled Ratatui lines.
///
/// Supports headings, bullet lists, inline code, bold text, and fenced code blocks.
pub fn render_markdown(
    text: &str,
    first_prefix: Option<(&str, Style)>,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut in_code_block = false;
    let mut is_first = true;

    for raw_line in text.split('\n') {
        let trimmed = raw_line.trim_start();
        if let Some(lang) = trimmed.strip_prefix("```") {
            in_code_block = !in_code_block;
            let fence_label = if in_code_block && !lang.trim().is_empty() {
                format!("┌─ {} ", lang.trim())
            } else if in_code_block {
                "┌───".to_owned()
            } else {
                "└───".to_owned()
            };
            push_with_prefix(
                &mut out,
                &mut is_first,
                first_prefix,
                vec![Span::styled(fence_label, theme.md_code_fence)],
            );
            continue;
        }

        if in_code_block {
            push_with_prefix(
                &mut out,
                &mut is_first,
                first_prefix,
                vec![
                    Span::styled("│ ", theme.md_code_fence),
                    Span::styled(raw_line.to_owned(), theme.md_code_block),
                ],
            );
            continue;
        }

        if let Some(heading) = strip_heading(trimmed) {
            push_with_prefix(
                &mut out,
                &mut is_first,
                first_prefix,
                vec![Span::styled(heading.to_owned(), theme.md_heading)],
            );
            continue;
        }

        if let Some((indent, item)) = strip_bullet(raw_line) {
            let mut spans = vec![Span::styled(format!("{indent}• "), theme.md_bullet)];
            spans.extend(parse_inline(item, theme.assistant_body, theme));
            push_with_prefix(&mut out, &mut is_first, first_prefix, spans);
            continue;
        }

        let spans = parse_inline(raw_line, theme.assistant_body, theme);
        push_with_prefix(&mut out, &mut is_first, first_prefix, spans);
    }

    out
}

fn push_with_prefix(
    out: &mut Vec<Line<'static>>,
    is_first: &mut bool,
    first_prefix: Option<(&str, Style)>,
    mut spans: Vec<Span<'static>>,
) {
    if *is_first {
        *is_first = false;
        if let Some((prefix, style)) = first_prefix {
            spans.insert(0, Span::styled(prefix.to_owned(), style));
        }
    }
    out.push(Line::from(spans));
}

fn strip_heading(trimmed: &str) -> Option<&str> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        trimmed[hashes..].strip_prefix(' ')
    } else {
        None
    }
}

fn strip_bullet(line: &str) -> Option<(&str, &str)> {
    let indent_len = line.bytes().take_while(|&b| b == b' ').count();
    let indent = &line[..indent_len];
    let rest = &line[indent_len..];
    rest.strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .map(|item| (indent, item))
}

fn parse_inline(text: &str, base: Style, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = text;

    while !rest.is_empty() {
        let next_tick = rest.find('`');
        let next_bold = rest.find("**");

        match (next_tick, next_bold) {
            (Some(t), Some(b)) if t < b => {
                if t > 0 {
                    spans.push(Span::styled(rest[..t].to_owned(), base));
                }
                let after = &rest[t + 1..];
                if let Some(end) = after.find('`') {
                    spans.push(Span::styled(after[..end].to_owned(), theme.md_inline_code));
                    rest = &after[end + 1..];
                } else {
                    spans.push(Span::styled(rest[t..].to_owned(), base));
                    break;
                }
            }

            (Some(t), None) => {
                if t > 0 {
                    spans.push(Span::styled(rest[..t].to_owned(), base));
                }
                let after = &rest[t + 1..];
                if let Some(end) = after.find('`') {
                    spans.push(Span::styled(after[..end].to_owned(), theme.md_inline_code));
                    rest = &after[end + 1..];
                } else {
                    spans.push(Span::styled(rest[t..].to_owned(), base));
                    break;
                }
            }

            (_, Some(b)) => {
                if b > 0 {
                    spans.push(Span::styled(rest[..b].to_owned(), base));
                }
                let after = &rest[b + 2..];
                if let Some(end) = after.find("**") {
                    spans.push(Span::styled(
                        after[..end].to_owned(),
                        base.add_modifier(Modifier::BOLD),
                    ));
                    rest = &after[end + 2..];
                } else {
                    spans.push(Span::styled(rest[b..].to_owned(), base));
                    break;
                }
            }

            (None, None) => {
                spans.push(Span::styled(rest.to_owned(), base));
                break;
            }
        }
    }

    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use ratatui::style::Modifier;

    use crate::theme::Theme;

    use super::render_markdown;

    #[test]
    fn render_markdown_styles_headings_bullets_inline_and_fenced_code() {
        let theme = Theme::default();
        let md = indoc! {"
            # Summary
            - Run `cargo test` with **bold**
            ```rust
            fn main() {}
            ```
        "}
        .trim_end();

        let lines = render_markdown(md, Some(("ox> ", theme.assistant_prefix)), &theme);
        assert_eq!(lines.len(), 5);

        // First line has prefix + heading
        assert_eq!(lines[0].spans[0].content, "ox> ");
        assert_eq!(lines[0].spans[1].content, "Summary");
        assert_eq!(lines[0].spans[1].style, theme.md_heading);

        // Bullet line has bullet + inline code + bold
        assert_eq!(lines[1].spans[0].content, "• ");
        assert_eq!(lines[1].spans[2].content, "cargo test");
        assert_eq!(lines[1].spans[2].style, theme.md_inline_code);
        assert!(
            lines[1].spans[4]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );

        // Fenced code block
        assert_eq!(lines[2].spans[0].content, "┌─ rust ");
        assert_eq!(lines[3].spans[0].content, "│ ");
        assert_eq!(lines[3].spans[1].content, "fn main() {}");
        assert_eq!(lines[4].spans[0].content, "└───");
    }
}
