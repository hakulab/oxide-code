use indoc::indoc;
use ratatui::style::Modifier;
use ratatui::text::Line;

use super::cache::complete_blocks_len;
use super::{
    CodeBlockSnippet, MarkdownCache, THEMATIC_BREAK_RULE, extract_code_blocks, render_markdown,
    render_markdown_incremental,
};
use crate::style::theme::Theme;
use crate::test_support::line_text;

fn rendered_lines(lines: &[Line<'_>]) -> Vec<String> {
    lines.iter().map(line_text).collect()
}

#[test]
fn render_markdown_styles_headings_bullets_inline_and_fenced_code() {
    let theme = Theme::default();
    let md = indoc! {"
        # Summary
        - Run `cargo test` with **bold**
        ```rust
        fn main() {}
        ```"
    };

    let lines = render_markdown(md, Some(("ox> ", theme.message.assistant_prefix)), &theme);
    assert_eq!(lines.len(), 5);

    assert_eq!(lines[0].spans[0].content, "ox> ");
    assert_eq!(lines[0].spans[1].content, "Summary");
    assert_eq!(lines[0].spans[1].style, theme.markdown.heading);

    assert_eq!(lines[1].spans[0].content, "• ");
    assert_eq!(lines[1].spans[2].content, "cargo test");
    assert_eq!(lines[1].spans[2].style, theme.markdown.inline_code);
    assert!(
        lines[1].spans[4]
            .style
            .add_modifier
            .contains(Modifier::BOLD)
    );

    let chrome_style = theme.markdown.code_fence.remove_modifier(Modifier::ITALIC);
    assert_eq!(lines[2].spans[0].content, "╭─ ");
    assert_eq!(lines[2].spans[0].style, chrome_style);
    assert_eq!(lines[2].spans[1].content, "rust");
    assert_eq!(lines[2].spans[1].style, theme.markdown.code_fence);
    assert_eq!(lines[3].spans[0].content, "│ ");
    assert_eq!(lines[3].spans[0].style, chrome_style);
    assert_eq!(lines[3].spans[1].content, "fn");
    assert_eq!(lines[3].spans[1].style, theme.code.keyword);
    assert_eq!(lines[3].spans[2].content, " main() {}");
    assert_eq!(lines[4].spans[0].content, "╰─");
    assert_eq!(lines[4].spans[0].style, chrome_style);
}

#[test]
fn render_markdown_styles_blockquotes_and_thematic_breaks() {
    let theme = Theme::default();
    let md = indoc! {"
        > Quoted with `code`
        >
        > Nested line

        ---
        ***
        ___"
    };

    let lines = render_markdown(md, None, &theme);
    assert_eq!(lines.len(), 6);

    assert_eq!(lines[0].spans[0].content, "│ ");
    assert_eq!(
        lines[0].spans[0].style,
        theme.markdown.blockquote.remove_modifier(Modifier::ITALIC)
    );
    assert_eq!(lines[0].spans[1].content, "Quoted with ");
    assert_eq!(lines[0].spans[1].style, theme.markdown.blockquote);
    assert_eq!(lines[0].spans[2].content, "code");
    assert_eq!(lines[0].spans[2].style, theme.markdown.inline_code);

    assert_eq!(lines[1].spans[0].content, "│ ");
    assert_eq!(lines[1].spans[1].content, "Nested line");

    assert_eq!(lines[2].spans.len(), 0);

    for line in &lines[3..6] {
        assert_eq!(line.spans[0].content, THEMATIC_BREAK_RULE);
        assert_eq!(line.spans[0].style, theme.markdown.rule);
    }
}

#[test]
fn render_markdown_styles_ordered_nested_and_task_lists() {
    let theme = Theme::default();
    let md = indoc! {"
        1. First
        2. Second
           - Nested bullet
        - [x] Done
        - [ ] Pending"
    };

    let lines = render_markdown(md, None, &theme);
    let rendered = rendered_lines(&lines);

    assert_eq!(
        rendered,
        vec![
            "1. First",
            "2. Second",
            "  • Nested bullet",
            "• [x] Done",
            "• [ ] Pending",
        ]
    );
}

#[test]
fn render_markdown_styles_italic_and_strikethrough() {
    let theme = Theme::default();
    let md = "Use *italic* and ~~removed~~ text.";

    let lines = render_markdown(md, None, &theme);
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0]
            .spans
            .iter()
            .any(|s| s.content == "italic" && s.style.add_modifier.contains(Modifier::ITALIC))
    );
    assert!(lines[0].spans.iter().any(|s| {
        s.content == "removed" && s.style.add_modifier.contains(Modifier::CROSSED_OUT)
    }));
}

#[test]
fn render_markdown_incremental_matches_full_rendering_across_streaming_chunks() {
    let theme = Theme::default();
    let prefix = Some(("ox> ", theme.message.assistant_prefix));
    let cases = [
        (
            "mixed blocks with prefix",
            prefix,
            indoc! {r#"
                # Plan

                > Important note

                ---

                - Step one with `ox`

                ```rust
                fn hello() {
                    println!("hi");
                }
                ```

                Done with **streaming**.

            "#},
        ),
        (
            "tables and multiline code",
            prefix,
            indoc! {"
                | Key | Value |
                | :--- | ---: |
                | `a` | 1 |

                ```rust
                /* multi
                line */
                fn run() -> usize { 42 }
                ```

                Done.

            "},
        ),
        (
            "leading pipe-free table",
            None,
            indoc! {"
                a | b
                ---|---
                1 | 2

                Done.

            "},
        ),
        (
            "inline links",
            prefix,
            indoc! {"
                See [docs](https://example.com) and http://example.com/path.

                Ref hakula139/oxide-code#1007 and `https://ignored.example.com`.

                Done.

            "},
        ),
        (
            "multiline inline formatting",
            None,
            indoc! {"
                Start with **bold across
                two lines** and *italic
                lines* and ~~struck
                lines~~ and [link
                label](https://example.com).

                Next paragraph.

            "},
        ),
    ];

    for (name, case_prefix, full) in cases {
        let mut cache = MarkdownCache::new();
        for end in 0..=full.len() {
            if !full.is_char_boundary(end) {
                continue;
            }
            let slice = &full[..end];
            let incremental = render_markdown_incremental(&mut cache, slice, case_prefix, &theme);
            let expected = render_markdown(slice, case_prefix, &theme);
            assert_eq!(
                incremental, expected,
                "{name}: mismatch at byte offset {end}"
            );
        }
        assert_eq!(cache.cached_len(), full.len(), "{name}: final cached_len");
    }
}

#[test]
fn render_markdown_incremental_resets_cache_on_theme_or_prefix_or_divergence() {
    let default_theme = Theme::default();
    let latte_theme =
        Theme::by_name("catppuccin-latte").expect("catppuccin-latte palette should load");
    let mut cache = MarkdownCache::new();

    let first = "# One\n\nTwo";
    let lines = render_markdown_incremental(&mut cache, first, None, &default_theme);
    assert_eq!(lines, render_markdown(first, None, &default_theme));
    assert!(cache.cached_len() > 0);

    let latte_lines = render_markdown_incremental(&mut cache, first, None, &latte_theme);
    assert_eq!(latte_lines, render_markdown(first, None, &latte_theme));

    let prefixed = render_markdown_incremental(
        &mut cache,
        first,
        Some(("ox> ", latte_theme.message.assistant_prefix)),
        &latte_theme,
    );
    assert_eq!(
        prefixed,
        render_markdown(
            first,
            Some(("ox> ", latte_theme.message.assistant_prefix)),
            &latte_theme
        )
    );

    let diverged = "# Different\n\nBody";
    let diverged_lines = render_markdown_incremental(&mut cache, diverged, None, &latte_theme);
    assert_eq!(
        diverged_lines,
        render_markdown(diverged, None, &latte_theme)
    );
}

#[test]
fn render_markdown_incremental_reuses_unchanged_trailing_code_block_and_commits_on_append() {
    let theme = Theme::default();
    let prefix = Some(("ox> ", theme.message.assistant_prefix));
    let initial = indoc! {r#"
        Intro paragraph.

        ```rust
        fn main() {
            println!("hi");
        }
        ```"#
    };
    let mut cache = MarkdownCache::new();

    let first = render_markdown_incremental(&mut cache, initial, prefix, &theme);
    let second = render_markdown_incremental(&mut cache, initial, prefix, &theme);

    let expected_initial = render_markdown(initial, prefix, &theme);
    assert_eq!(first, expected_initial);
    assert_eq!(second, expected_initial);
    assert_eq!(cache.cached_len(), "Intro paragraph.\n\n".len());

    let appended = format!("{initial}\n\nAfter code.");
    let third = render_markdown_incremental(&mut cache, &appended, prefix, &theme);
    let fourth = render_markdown_incremental(&mut cache, &appended, prefix, &theme);

    let expected_appended = render_markdown(&appended, prefix, &theme);
    assert_eq!(third, expected_appended);
    assert_eq!(fourth, expected_appended);
    assert_eq!(cache.cached_len(), initial.len() + "\n\n".len());

    let edited_tail = format!("{initial}\n\nUpdated tail.");
    let fifth = render_markdown_incremental(&mut cache, &edited_tail, prefix, &theme);

    assert_eq!(fifth, render_markdown(&edited_tail, prefix, &theme));
}

#[test]
fn complete_blocks_len_defers_unclosed_fenced_code_blocks() {
    assert_eq!(complete_blocks_len("no newline yet"), 0);
    assert_eq!(complete_blocks_len("line 1\nline 2"), "line 1\n".len());
    assert_eq!(complete_blocks_len("line 1\n\nline 2"), "line 1\n\n".len());

    let unclosed = indoc! {"
        intro

        ```rust
        fn main() {}

        still inside
    "};
    assert_eq!(complete_blocks_len(unclosed), "intro\n\n".len());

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

        tail"
    };
    assert_eq!(complete_blocks_len(closed_with_tail), closed_prefix.len());
}

#[test]
fn render_markdown_with_options_formats_code_blocks_with_fence_chrome() {
    let theme = Theme::default();
    let cases = [
        (
            "labeled unicode code block",
            indoc! {"
                ```rust
                fn main() {}
                ```"
            },
            false,
            vec!["╭─ rust", "│ fn main() {}", "╰─"],
        ),
        (
            "unlabeled unicode code block",
            indoc! {"
                ```
                plain
                ```"
            },
            false,
            vec!["╭─", "│ plain", "╰─"],
        ),
        (
            "labeled ascii code block",
            indoc! {"
                ```rust
                fn main() {}
                ```"
            },
            true,
            vec!["+- rust", "| fn main() {}", "+-"],
        ),
        (
            "unlabeled ascii code block",
            indoc! {"
                ```
                plain
                ```"
            },
            true,
            vec!["+-", "| plain", "+-"],
        ),
        (
            "empty labeled unicode code block",
            indoc! {"
                ```rust
                ```"
            },
            false,
            vec!["╭─ rust", "╰─"],
        ),
        (
            "empty unlabeled ascii code block",
            indoc! {"
                ```
                ```"
            },
            true,
            vec!["+-", "+-"],
        ),
    ];

    for (name, md, ascii, expected) in cases {
        let lines = super::render_markdown_with_options(md, None, &theme, Some(20), ascii);
        assert_eq!(rendered_lines(&lines), expected, "{name}");
    }
}

#[test]
fn render_markdown_renders_gfm_table_borders_alignment_and_inline_styles() {
    let theme = Theme::default();
    let md = indoc! {"
        | Left | Center | Right |
        | :--- | :---: | ---: |
        | `ox` | **hi** | 7 |"
    };

    let lines = render_markdown(md, None, &theme);
    assert_eq!(lines.len(), 5);

    let rendered = rendered_lines(&lines);

    assert_eq!(rendered[0], "┌──────┬────────┬───────┐");
    assert_eq!(rendered[1], "│ Left │ Center │ Right │");
    assert_eq!(rendered[2], "├──────┼────────┼───────┤");
    assert_eq!(rendered[3], "│ ox   │   hi   │     7 │");
    assert_eq!(rendered[4], "└──────┴────────┴───────┘");

    assert_eq!(lines[0].spans[0].style, theme.markdown.table_border);
    assert_eq!(lines[2].spans[0].style, theme.markdown.table_border);
    assert_eq!(lines[4].spans[0].style, theme.markdown.table_border);
    assert!(
        lines[1]
            .spans
            .iter()
            .any(|s| s.content == "Left" && s.style == theme.markdown.table_header)
    );

    assert!(
        lines[3]
            .spans
            .iter()
            .any(|s| s.content == "ox" && s.style == theme.markdown.inline_code)
    );
    assert!(
        lines[3]
            .spans
            .iter()
            .any(|s| s.content == "hi" && s.style.add_modifier.contains(Modifier::BOLD))
    );
}

#[test]
fn render_markdown_aligns_cjk_and_emoji_table_cells_by_display_width() {
    let theme = Theme::default();
    let md = indoc! {"
        | Lang | Tag |
        | :--- | ---: |
        | 日本語 | 🦀 |
        | Rust | ok |"
    };

    let lines = render_markdown(md, None, &theme);
    assert_eq!(lines.len(), 6);

    let widths: Vec<usize> = lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
                .sum()
        })
        .collect();

    let expected_width = widths[0];
    for (idx, w) in widths.iter().enumerate() {
        assert_eq!(
            *w, expected_width,
            "row {idx} display width should match top border"
        );
    }
}

#[test]
fn render_markdown_truncates_narrow_table_with_multibyte_utf8_without_panicking() {
    let theme = Theme::default();
    let md = indoc! {"
        | Column | Description |
        | --- | --- |
        | 日本語テスト | 🦀 very long description |"
    };

    let lines = super::render_markdown_with_width(md, None, &theme, Some(20));
    assert_eq!(lines.len(), 5);

    let rendered = rendered_lines(&lines);

    assert!(rendered[3].contains('…'));
    for (idx, row) in rendered.iter().enumerate() {
        assert!(
            unicode_width::UnicodeWidthStr::width(row.as_str()) <= 20,
            "row {idx} exceeded max width 20: {row:?}"
        );
    }
}

#[test]
fn render_markdown_handles_uneven_table_row_column_counts() {
    let theme = Theme::default();
    let md = indoc! {"
        | A | B | C |
        | --- | --- | --- |
        | only |
        | x | y | z | extra |"
    };

    let lines = render_markdown(md, None, &theme);
    assert_eq!(lines.len(), 6);

    let rendered = rendered_lines(&lines);

    assert_eq!(rendered[0].chars().count(), rendered[3].chars().count());
    assert_eq!(rendered[0].chars().count(), rendered[4].chars().count());
}

#[test]
fn render_markdown_renders_inline_links_without_escape_bytes_and_extracts_links() {
    let theme = Theme::default();
    let md = indoc! {"
        See [docs](https://example.com/docs), https://example.com/bare., and hakula139/oxide-code#1007.
        Skip `https://ignored.example.com` and code blocks:
        ```
        https://also-ignored.example.com
        ```"
    };

    let lines = render_markdown(md, None, &theme);
    let first_line = &lines[0];
    for span in &first_line.spans {
        assert!(
            !span.content.contains('\x1b'),
            "Ratatui spans must never contain escape bytes: {:?}",
            span.content
        );
    }

    let link_spans: Vec<&str> = first_line
        .spans
        .iter()
        .filter(|s| {
            s.style.fg == theme.markdown.link.fg
                && s.style.add_modifier.contains(Modifier::UNDERLINED)
        })
        .map(|s| s.content.as_ref())
        .collect();
    assert_eq!(
        link_spans,
        vec![
            "docs",
            "https://example.com/bare",
            "hakula139/oxide-code#1007",
        ]
    );

    let extracted = super::extract_links(md);
    assert_eq!(
        extracted,
        vec![
            super::Hyperlink {
                label: "docs".into(),
                url: "https://example.com/docs".into(),
            },
            super::Hyperlink {
                label: "https://example.com/bare".into(),
                url: "https://example.com/bare".into(),
            },
            super::Hyperlink {
                label: "hakula139/oxide-code#1007".into(),
                url: "https://github.com/hakula139/oxide-code/issues/1007".into(),
            },
        ]
    );
}

#[test]
fn render_markdown_underlines_links_inside_gfm_tables() {
    let theme = Theme::default();
    let md = indoc! {"
        | Item | Link |
        | --- | --- |
        | Guide | [docs](https://example.com) |
        | Plain | text |"
    };

    let lines = render_markdown(md, None, &theme);
    assert_eq!(lines.len(), 6);
    for line in &lines {
        for span in &line.spans {
            assert!(
                !span.content.contains('\x1b'),
                "table spans must never contain escape bytes: {:?}",
                span.content
            );
        }
    }

    let docs_span = lines
        .iter()
        .flat_map(|line| &line.spans)
        .find(|span| span.content == "docs")
        .expect("table link span");
    assert_eq!(docs_span.style.fg, theme.markdown.link.fg);
    assert!(docs_span.style.add_modifier.contains(Modifier::UNDERLINED));

    let row_widths: Vec<usize> = lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| unicode_width::UnicodeWidthStr::width(span.content.as_ref()))
                .sum()
        })
        .collect();
    assert!(
        row_widths.iter().all(|&w| w == row_widths[0]),
        "all table rows must preserve exact column alignment: {row_widths:?}"
    );
}

#[test]
fn render_markdown_renders_nested_blockquotes_and_indented_code_blocks() {
    let theme = Theme::default();
    let md = indoc! {"
        > outer
        > > inner

            let x = 1;"
    };

    let lines = render_markdown(md, None, &theme);
    let rendered = rendered_lines(&lines);

    assert_eq!(
        rendered,
        vec!["│ outer", "│ │ inner", "", "╭─", "│ let x = 1;", "╰─"]
    );
}

#[test]
fn render_markdown_preserves_blank_lines_after_multibyte_utf8_blocks() {
    let theme = Theme::default();
    let md = indoc! {"
        Hello 世界

        - 项目一

        ```rust
        let x = 1;
        ```

        ---

        Done…
    "};

    let lines = render_markdown(md, None, &theme);
    let rendered = rendered_lines(&lines);

    assert_eq!(rendered[0], "Hello 世界");
    assert_eq!(rendered[1], "");
    assert_eq!(rendered[2], "• 项目一");
    assert_eq!(rendered[3], "");
    assert_eq!(rendered[4], "╭─ rust");
    assert_eq!(rendered[5], "│ let x = 1;");
    assert_eq!(rendered[6], "╰─");
    assert_eq!(rendered[7], "");
    assert_eq!(rendered[8], THEMATIC_BREAK_RULE);
    assert_eq!(rendered[9], "");
    assert_eq!(rendered[10], "Done…");
}

#[test]
fn extract_code_blocks_handles_fenced_unlabeled_and_multiple_blocks() {
    let md = indoc! {r#"
        Intro text with `inline code`.

        ```rust title=main.rs
        fn main() {
            println!("hi");
        }
        ```

        Some explanation.

        ```
        plain text block
        ```
    "#};

    let blocks = extract_code_blocks(md);
    assert_eq!(
        blocks,
        vec![
            CodeBlockSnippet {
                lang: "rust".into(),
                code: indoc! {r#"
                    fn main() {
                        println!("hi");
                    }
                "#}
                .into(),
            },
            CodeBlockSnippet {
                lang: String::new(),
                code: "plain text block\n".into(),
            },
        ]
    );
}

#[test]
fn extract_code_blocks_returns_empty_when_none_present() {
    assert_eq!(
        extract_code_blocks("Just a paragraph with `inline` code."),
        Vec::new()
    );
}
