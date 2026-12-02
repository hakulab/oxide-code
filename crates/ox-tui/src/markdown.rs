//! Lightweight Markdown renderer with incremental block caching for assistant transcripts.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::Theme;

/// Horizontal rule glyph repeated for Markdown thematic breaks.
const THEMATIC_BREAK_RULE: &str = "────────────────────";

/// Incremental Markdown block cache for streaming assistant responses.
///
/// Caches rendered lines for closed top-level blocks (complete lines outside open fenced code
/// blocks) so each streaming update only re-parses the trailing unclosed block.
#[derive(Debug, Clone, Default)]
pub struct MarkdownCache {
    cached_prefix: String,
    cached_lines: Vec<Line<'static>>,
    theme: Option<Theme>,
    first_prefix: Option<(String, Style)>,
    width: Option<u16>,
}

impl MarkdownCache {
    /// Creates an empty incremental Markdown cache.
    pub const fn new() -> Self {
        Self {
            cached_prefix: String::new(),
            cached_lines: Vec::new(),
            theme: None,
            first_prefix: None,
            width: None,
        }
    }

    /// Clears all cached blocks.
    pub fn clear(&mut self) {
        self.cached_prefix.clear();
        self.cached_lines.clear();
        self.theme = None;
        self.first_prefix = None;
        self.width = None;
    }

    /// Returns the byte length of the cached closed-block prefix.
    pub const fn cached_len(&self) -> usize {
        self.cached_prefix.len()
    }
}

/// Renders a Markdown string into styled Ratatui lines.
///
/// Supports headings, bullet lists, blockquotes, thematic breaks, inline code, bold text, and
/// fenced code blocks.
pub fn render_markdown(
    text: &str,
    first_prefix: Option<(&str, Style)>,
    theme: &Theme,
) -> Vec<Line<'static>> {
    render_markdown_with_width(text, first_prefix, theme, None)
}

/// Renders a Markdown string into styled Ratatui lines using an optional viewport `width` for
/// horizontal rules and code fence headers.
pub fn render_markdown_with_width(
    text: &str,
    first_prefix: Option<(&str, Style)>,
    theme: &Theme,
    width: Option<u16>,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut in_code_block = false;
    let mut is_first = true;
    let rule_width = width.map(|w| usize::from(w).clamp(12, 60));

    for raw_line in text.split('\n') {
        let trimmed = raw_line.trim_start();
        if let Some(lang) = trimmed.strip_prefix("```") {
            in_code_block = !in_code_block;
            let fence_label = format_code_fence(in_code_block, lang.trim(), rule_width);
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

        if is_thematic_break(trimmed) {
            let rule = rule_width.map_or_else(|| THEMATIC_BREAK_RULE.to_owned(), |w| "─".repeat(w));
            push_with_prefix(
                &mut out,
                &mut is_first,
                first_prefix,
                vec![Span::styled(rule, theme.md_rule)],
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

        if let Some(quote) = strip_blockquote(trimmed) {
            let mut spans = vec![Span::styled("│ ", theme.md_blockquote)];
            spans.extend(parse_inline(quote, theme.md_blockquote, theme));
            push_with_prefix(&mut out, &mut is_first, first_prefix, spans);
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

/// Incrementally renders a Markdown string using `cache`, reusing closed top-level blocks.
///
/// Produces output identical to [`render_markdown`] while avoiding re-parsing closed blocks during
/// streaming updates.
pub fn render_markdown_incremental(
    cache: &mut MarkdownCache,
    text: &str,
    first_prefix: Option<(&str, Style)>,
    theme: &Theme,
) -> Vec<Line<'static>> {
    render_markdown_incremental_with_width(cache, text, first_prefix, theme, None)
}

/// Incrementally renders a Markdown string using `cache` and an optional viewport `width`.
pub fn render_markdown_incremental_with_width(
    cache: &mut MarkdownCache,
    text: &str,
    first_prefix: Option<(&str, Style)>,
    theme: &Theme,
    width: Option<u16>,
) -> Vec<Line<'static>> {
    let prefix_changed = match (&cache.first_prefix, first_prefix) {
        (Some((cached_text, cached_style)), Some((prefix, style))) => {
            cached_text != prefix || *cached_style != style
        }

        (None, None) => false,

        _ => true,
    };

    if cache.theme.as_ref() != Some(theme)
        || cache.width != width
        || prefix_changed
        || !text.starts_with(&cache.cached_prefix)
    {
        cache.clear();
        cache.theme = Some(theme.clone());
        cache.first_prefix = first_prefix.map(|(prefix, style)| (prefix.to_owned(), style));
        cache.width = width;
    }

    let remaining = &text[cache.cached_prefix.len()..];
    let newly_closed = complete_blocks_len(remaining);
    if newly_closed > 0 {
        let block_prefix = if cache.cached_prefix.is_empty() {
            first_prefix
        } else {
            None
        };
        let closed_lines =
            render_markdown_with_width(&remaining[..newly_closed - 1], block_prefix, theme, width);
        cache.cached_lines.extend(closed_lines);
        cache.cached_prefix.push_str(&remaining[..newly_closed]);
    }

    let tail = &text[cache.cached_prefix.len()..];
    let tail_prefix = if cache.cached_prefix.is_empty() {
        first_prefix
    } else {
        None
    };
    let tail_lines = render_markdown_with_width(tail, tail_prefix, theme, width);

    let mut out = Vec::with_capacity(cache.cached_lines.len() + tail_lines.len());
    out.extend(cache.cached_lines.iter().cloned());
    out.extend(tail_lines);
    out
}

fn format_code_fence(opening: bool, lang: &str, rule_width: Option<usize>) -> String {
    match (opening, rule_width) {
        (true, Some(w)) if !lang.is_empty() => {
            let header = format!("╭─ {lang} ");
            let pad = w.saturating_sub(header.chars().count());
            format!("{header}{}", "─".repeat(pad))
        }

        (true, Some(w)) => format!("╭{}", "─".repeat(w.saturating_sub(1))),

        (false, Some(w)) => format!("╰{}", "─".repeat(w.saturating_sub(1))),

        (true, None) if !lang.is_empty() => format!("┌─ {lang} "),

        (true, None) => "┌───".to_owned(),

        (false, None) => "└───".to_owned(),
    }
}

/// Returns the byte length of the longest prefix of `text` ending with `'\n'` whose top-level
/// blocks are all closed (not inside an unclosed fenced code block).
fn complete_blocks_len(text: &str) -> usize {
    let mut in_code_block = false;
    let mut last_closed = 0;
    let mut offset = 0;

    for segment in text.split_inclusive('\n') {
        offset += segment.len();
        let has_newline = segment.ends_with('\n');
        let line = segment.strip_suffix('\n').unwrap_or(segment);
        if line.trim_start().starts_with("```") {
            in_code_block = !in_code_block;
        }
        if has_newline && !in_code_block {
            last_closed = offset;
        }
    }

    last_closed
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

fn is_thematic_break(trimmed: &str) -> bool {
    let mut marker = None;
    let mut count = 0usize;

    for ch in trimmed.chars() {
        match ch {
            ' ' | '\t' => {}

            '-' | '*' | '_' => {
                if let Some(prev) = marker {
                    if prev != ch {
                        return false;
                    }
                } else {
                    marker = Some(ch);
                }
                count += 1;
            }

            _ => return false,
        }
    }

    count >= 3
}

fn strip_heading(trimmed: &str) -> Option<&str> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        trimmed[hashes..].strip_prefix(' ')
    } else {
        None
    }
}

fn strip_blockquote(trimmed: &str) -> Option<&str> {
    trimmed
        .strip_prefix("> ")
        .or_else(|| trimmed.strip_prefix('>').filter(|rest| rest.is_empty()))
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

        if let Some(t) = next_tick
            && next_bold.is_none_or(|b| t < b)
        {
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
        } else if let Some(b) = next_bold {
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
        } else {
            spans.push(Span::styled(rest.to_owned(), base));
            break;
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

    use super::{
        MarkdownCache, THEMATIC_BREAK_RULE, complete_blocks_len, is_thematic_break,
        render_markdown, render_markdown_incremental,
    };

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

    #[test]
    fn render_markdown_styles_blockquotes_and_thematic_breaks() {
        let theme = Theme::default();
        let md = indoc! {"
            > Quoted with `code`
            >
            ---
            ***
            ___
        "}
        .trim_end();

        let lines = render_markdown(md, None, &theme);
        assert_eq!(lines.len(), 5);

        // Blockquote with inline code
        assert_eq!(lines[0].spans[0].content, "│ ");
        assert_eq!(lines[0].spans[0].style, theme.md_blockquote);
        assert_eq!(lines[0].spans[1].content, "Quoted with ");
        assert_eq!(lines[0].spans[2].content, "code");
        assert_eq!(lines[0].spans[2].style, theme.md_inline_code);

        // Empty blockquote line
        assert_eq!(lines[1].spans[0].content, "│ ");

        // Thematic breaks
        for line in &lines[2..5] {
            assert_eq!(line.spans[0].content, THEMATIC_BREAK_RULE);
            assert_eq!(line.spans[0].style, theme.md_rule);
        }
    }

    #[test]
    fn render_markdown_incremental_matches_full_rendering_across_streaming_chunks() {
        let theme = Theme::default();
        let prefix = Some(("ox> ", theme.assistant_prefix));
        let full = indoc! {"
            # Plan
            > Important note
            ---
            - Step one with `ox`
            ```rust
            fn hello() {
                println!(\"hi\");
            }
            ```
            Done with **streaming**.
        "};

        let mut cache = MarkdownCache::new();
        for end in 0..=full.len() {
            if !full.is_char_boundary(end) {
                continue;
            }
            let slice = &full[..end];
            let incremental = render_markdown_incremental(&mut cache, slice, prefix, &theme);
            let expected = render_markdown(slice, prefix, &theme);
            assert_eq!(incremental, expected, "mismatch at byte offset {end}");
        }
        assert_eq!(cache.cached_len(), full.len());
    }

    #[test]
    fn render_markdown_incremental_resets_cache_on_theme_or_prefix_or_divergence() {
        let default_theme = Theme::default();
        let mocha_theme =
            Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha palette should load");
        let mut cache = MarkdownCache::new();

        let first = "# One\nTwo";
        let lines = render_markdown_incremental(&mut cache, first, None, &default_theme);
        assert_eq!(lines, render_markdown(first, None, &default_theme));
        assert!(cache.cached_len() > 0);

        // Theme change invalidates cache
        let mocha_lines = render_markdown_incremental(&mut cache, first, None, &mocha_theme);
        assert_eq!(mocha_lines, render_markdown(first, None, &mocha_theme));

        // Prefix change invalidates cache
        let prefixed = render_markdown_incremental(
            &mut cache,
            first,
            Some(("ox> ", mocha_theme.assistant_prefix)),
            &mocha_theme,
        );
        assert_eq!(
            prefixed,
            render_markdown(
                first,
                Some(("ox> ", mocha_theme.assistant_prefix)),
                &mocha_theme
            )
        );

        // Divergent text invalidates cache
        let diverged = "# Different\nBody";
        let diverged_lines = render_markdown_incremental(&mut cache, diverged, None, &mocha_theme);
        assert_eq!(
            diverged_lines,
            render_markdown(diverged, None, &mocha_theme)
        );
    }

    #[test]
    fn complete_blocks_len_defers_unclosed_fenced_code_blocks() {
        assert_eq!(complete_blocks_len("no newline yet"), 0);
        assert_eq!(complete_blocks_len("line 1\nline 2"), "line 1\n".len());

        let unclosed = indoc! {"
            intro
            ```rust
            fn main() {}
        "};
        assert_eq!(complete_blocks_len(unclosed), "intro\n".len());

        let closed_prefix = indoc! {"
            intro
            ```rust
            fn main() {}
            ```
        "};
        let closed_with_tail = indoc! {"
            intro
            ```rust
            fn main() {}
            ```
            tail
        "}
        .trim_end();
        assert_eq!(complete_blocks_len(closed_with_tail), closed_prefix.len());
    }

    #[test]
    fn is_thematic_break_validates_rule_syntax() {
        assert!(is_thematic_break("---"));
        assert!(is_thematic_break("- - -"));
        assert!(is_thematic_break("*****"));
        assert!(is_thematic_break("___"));
        assert!(!is_thematic_break("--"));
        assert!(!is_thematic_break("-*-"));
        assert!(!is_thematic_break("--- text"));
    }

    #[test]
    fn render_markdown_with_width_formats_code_fences_and_rules() {
        let theme = Theme::default();
        let cases = [
            (
                "labeled fence with width",
                indoc! {"
                    ```rust
                    fn main() {}
                    ```
                "}
                .trim_end(),
                Some(20),
                "╭─ rust ────────────",
                "╰───────────────────",
            ),
            (
                "unlabeled fence with width",
                indoc! {"
                    ```
                    plain
                    ```
                "}
                .trim_end(),
                Some(16),
                "╭───────────────",
                "╰───────────────",
            ),
        ];

        for (name, md, width, expected_open, expected_close) in cases {
            let lines = super::render_markdown_with_width(md, None, &theme, width);
            let rendered: Vec<String> = lines
                .iter()
                .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect();

            assert_eq!(
                rendered.first().map(String::as_str),
                Some(expected_open),
                "{name}"
            );
            assert_eq!(
                rendered.last().map(String::as_str),
                Some(expected_close),
                "{name}"
            );
        }
    }
}
