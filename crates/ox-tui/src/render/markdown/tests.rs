use indoc::indoc;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

use super::cache::complete_blocks_len;
use super::{
    CodeBlockCopyAnchor, CodeBlockSnippet, MarkdownCache, MarkdownOptions, THEMATIC_BREAK_RULE,
    extract_code_blocks, render_inline_markdown, render_markdown, render_markdown_incremental,
    render_markdown_incremental_with_anchors, render_markdown_with_anchors,
};
use crate::style::theme::Theme;
use crate::test_support::line_text;

#[test]
fn render_markdown_styles_headings_bullets_inline_and_fenced_code() {
    let theme = Theme::default();
    let md = indoc! {"
        # Summary
        - Run `cargo test` with **bold**
        ```rust
        fn main() {}
        ```
    "};

    let opts = MarkdownOptions::new(&theme).first_prefix("ox> ", theme.message.user_prefix);
    let lines = render_markdown(md, &opts);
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
        ___
    "};

    let lines = render_markdown(md, &MarkdownOptions::new(&theme));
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
fn render_markdown_clamps_thematic_break_width_without_wrapping_below_12_cols() {
    let theme = Theme::default();
    for (viewport, expected_chars) in [(0_u16, 1), (1, 1), (5, 5), (11, 11), (12, 12), (80, 60)] {
        let opts = MarkdownOptions::new(&theme).width(Some(viewport));
        let lines = render_markdown("---", &opts);
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0].spans[0].content,
            "─".repeat(expected_chars),
            "viewport width {viewport}"
        );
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
        - [ ] Pending
    "};

    let lines = render_markdown(md, &MarkdownOptions::new(&theme));

    insta::assert_snapshot!(rendered_text(&lines), @"
    1. First
    2. Second
       • Nested bullet
    • [x] Done
    • [ ] Pending
    ");
}

#[test]
fn render_markdown_styles_italic_and_strikethrough() {
    let theme = Theme::default();
    let md = "Use *italic* and ~~removed~~ text.";

    let lines = render_markdown(md, &MarkdownOptions::new(&theme));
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
    let prefix = Some(("ox> ", theme.message.user_prefix));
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

                Ref owner/repo#1007 and `https://ignored.example.com`.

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
        let mut opts = MarkdownOptions::new(&theme);
        if let Some((prefix, style)) = case_prefix {
            opts = opts.first_prefix(prefix, style);
        }
        let mut cache = MarkdownCache::new();
        for end in 0..=full.len() {
            if !full.is_char_boundary(end) {
                continue;
            }
            let slice = &full[..end];
            let incremental = render_markdown_incremental(&mut cache, slice, &opts);
            let expected = render_markdown(slice, &opts);
            assert_eq!(
                incremental, expected,
                "{name}: mismatch at byte offset {end}"
            );
        }
        assert!(
            cache.cached_len() > 0 && cache.cached_len() < full.len(),
            "{name}: expected earlier blocks committed and trailing block kept mutable"
        );
    }
}

#[test]
fn render_markdown_incremental_resets_cache_on_theme_or_prefix_or_divergence() {
    let default_theme = Theme::default();
    let latte_theme =
        Theme::by_name("catppuccin-latte").expect("catppuccin-latte palette should load");
    let mut cache = MarkdownCache::new();

    let first = indoc! {"
        ---

        Two
    "};
    let default_opts = MarkdownOptions::new(&default_theme);
    let lines = render_markdown_incremental(&mut cache, first, &default_opts);
    assert_eq!(lines, render_markdown(first, &default_opts));
    assert!(cache.cached_len() > 0);

    let latte_opts = MarkdownOptions::new(&latte_theme);
    let latte_lines = render_markdown_incremental(&mut cache, first, &latte_opts);
    assert_eq!(latte_lines, render_markdown(first, &latte_opts));

    let prefixed_opts = latte_opts.first_prefix("ox> ", latte_theme.message.user_prefix);
    let prefixed = render_markdown_incremental(&mut cache, first, &prefixed_opts);
    assert_eq!(prefixed, render_markdown(first, &prefixed_opts));

    let styled_opts = prefixed_opts.base_style(latte_theme.tool.body);
    let styled = render_markdown_incremental(&mut cache, first, &styled_opts);
    assert_eq!(styled, render_markdown(first, &styled_opts));
    assert_ne!(styled, prefixed);

    let narrow_opts = styled_opts.width(Some(10));
    let narrow = render_markdown_incremental(&mut cache, first, &narrow_opts);
    assert_eq!(narrow, render_markdown(first, &narrow_opts));
    assert_ne!(narrow, styled);

    let ascii_opts = narrow_opts.ascii(true);
    let ascii = render_markdown_incremental(&mut cache, first, &ascii_opts);
    assert_eq!(ascii, render_markdown(first, &ascii_opts));
    assert_ne!(ascii, narrow);

    let diverged = indoc! {"
        # Different

        Body
    "};
    let diverged_lines = render_markdown_incremental(&mut cache, diverged, &latte_opts);
    assert_eq!(diverged_lines, render_markdown(diverged, &latte_opts));
}

#[test]
fn render_markdown_incremental_reuses_unchanged_trailing_code_block_and_commits_on_append() {
    let theme = Theme::default();
    let opts = MarkdownOptions::new(&theme).first_prefix("ox> ", theme.message.user_prefix);
    let initial = indoc! {r#"
        Intro paragraph.

        ```rust
        fn main() {
            println!("hi");
        }
        ```"#
    };
    let mut cache = MarkdownCache::new();

    let first = render_markdown_incremental(&mut cache, initial, &opts);
    let second = render_markdown_incremental(&mut cache, initial, &opts);

    let expected_initial = render_markdown(initial, &opts);
    assert_eq!(first, expected_initial);
    assert_eq!(second, expected_initial);
    assert_eq!(cache.cached_len(), "Intro paragraph.\n\n".len());

    let appended = format!("{initial}\n\nAfter code.");
    let third = render_markdown_incremental(&mut cache, &appended, &opts);
    let fourth = render_markdown_incremental(&mut cache, &appended, &opts);

    let expected_appended = render_markdown(&appended, &opts);
    assert_eq!(third, expected_appended);
    assert_eq!(fourth, expected_appended);
    assert_eq!(cache.cached_len(), initial.len() + "\n\n".len());

    let edited_tail = format!("{initial}\n\nUpdated tail.");
    let fifth = render_markdown_incremental(&mut cache, &edited_tail, &opts);

    assert_eq!(fifth, render_markdown(&edited_tail, &opts));
}

#[test]
fn complete_blocks_len_defers_unclosed_fenced_code_blocks() {
    assert_eq!(complete_blocks_len("no newline yet"), 0);
    assert_eq!(complete_blocks_len("line 1\nline 2"), 0);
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
fn render_markdown_formats_code_blocks_with_fence_chrome() {
    let theme = Theme::default();
    let cases = [
        (
            "labeled unicode",
            indoc! {"
                ```rust
                fn main() {}
                ```
            "},
            false,
        ),
        (
            "unlabeled unicode",
            indoc! {"
                ```
                plain
                ```
            "},
            false,
        ),
        (
            "labeled ascii",
            indoc! {"
                ```rust
                fn main() {}
                ```
            "},
            true,
        ),
        (
            "unlabeled ascii",
            indoc! {"
                ```
                plain
                ```
            "},
            true,
        ),
        (
            "empty labeled unicode",
            indoc! {"
                ```rust
                ```
            "},
            false,
        ),
        (
            "empty unlabeled ascii",
            indoc! {"
                ```
                ```
            "},
            true,
        ),
    ];

    let rendered = cases
        .into_iter()
        .map(|(name, md, ascii)| {
            let opts = MarkdownOptions::new(&theme).width(Some(20)).ascii(ascii);
            let lines = render_markdown(md, &opts);
            format!("=== {name} ===\n{}", rendered_text(&lines))
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    insta::assert_snapshot!(rendered, @"
    === labeled unicode ===
    ╭─ rust
    │ fn main() {}
    ╰─

    === unlabeled unicode ===
    ╭─
    │ plain
    ╰─

    === labeled ascii ===
    +- rust
    | fn main() {}
    +-

    === unlabeled ascii ===
    +-
    | plain
    +-

    === empty labeled unicode ===
    ╭─ rust
    ╰─

    === empty unlabeled ascii ===
    +-
    +-
    ");
}

#[test]
fn render_markdown_renders_gfm_table_borders_alignment_and_inline_styles() {
    let theme = Theme::default();
    let md = indoc! {"
        | Left | Center | Right |
        | :--- | :---: | ---: |
        | `ox` | **hi** | 7 |
    "};

    let lines = render_markdown(md, &MarkdownOptions::new(&theme));

    insta::assert_snapshot!(rendered_text(&lines), @"
    ┌──────┬────────┬───────┐
    │ Left │ Center │ Right │
    ├──────┼────────┼───────┤
    │ ox   │   hi   │     7 │
    └──────┴────────┴───────┘
    ");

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
        | Rust | ok |
    "};

    let lines = render_markdown(md, &MarkdownOptions::new(&theme));
    insta::assert_snapshot!(rendered_text(&lines), @"
    ┌────────┬─────┐
    │ Lang   │ Tag │
    ├────────┼─────┤
    │ 日本語 │  🦀 │
    │ Rust   │  ok │
    └────────┴─────┘
    ");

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
        | 日本語テスト | 🦀 very long description |
    "};

    let opts = MarkdownOptions::new(&theme).width(Some(20));
    let lines = render_markdown(md, &opts);
    let rendered = rendered_text(&lines);
    // cspell:ignore Descr
    insta::assert_snapshot!(rendered, @"
    ┌─────────┬────────┐
    │ Column  │ Descr… │
    ├─────────┼────────┤
    │ 日本語… │ 🦀 ve… │
    └─────────┴────────┘
    ");

    for (idx, row) in rendered.lines().enumerate() {
        assert!(
            unicode_width::UnicodeWidthStr::width(row) <= 20,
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
        | x | y | z | extra |
    "};

    let lines = render_markdown(md, &MarkdownOptions::new(&theme));
    insta::assert_snapshot!(rendered_text(&lines), @"
    ┌──────┬───┬───┐
    │ A    │ B │ C │
    ├──────┼───┼───┤
    │ only │   │   │
    │ x    │ y │ z │
    └──────┴───┴───┘
    ");
}

#[test]
fn render_markdown_renders_inline_links_without_escape_bytes_and_extracts_links() {
    let theme = Theme::default();
    let md = indoc! {"
        See [docs](https://example.com/docs), https://example.com/bare., and owner/repo#1007.
        Skip `https://ignored.example.com` and code blocks:
        ```
        https://also-ignored.example.com
        ```
    "};

    let lines = render_markdown(md, &MarkdownOptions::new(&theme));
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
        vec!["docs", "https://example.com/bare", "owner/repo#1007",]
    );
}

#[test]
fn render_markdown_underlines_links_inside_gfm_tables() {
    let theme = Theme::default();
    let md = indoc! {"
        | Item | Link |
        | --- | --- |
        | Guide | [docs](https://example.com) |
        | Plain | text |
    "};

    let lines = render_markdown(md, &MarkdownOptions::new(&theme));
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

            let x = 1;
    "};

    let lines = render_markdown(md, &MarkdownOptions::new(&theme));
    insta::assert_snapshot!(rendered_text(&lines), @"
    │ outer
    │ │ inner

    ╭─
    │ let x = 1;
    ╰─
    ");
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

    let lines = render_markdown(md, &MarkdownOptions::new(&theme));
    insta::assert_snapshot!(rendered_text(&lines), @"
    Hello 世界

    • 项目一

    ╭─ rust
    │ let x = 1;
    ╰─

    ────────────────────

    Done…
    ");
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
fn render_markdown_ascii_renders_tables_blockquotes_bullets_and_rules() {
    let theme = Theme::default();
    let md = indoc! {"
        > Quoted line
        > > Nested quote

        - Outer bullet
          - Inner bullet

        ---

        | Key | Val |
        | :--- | ---: |
        | alpha | 1 |
    "};

    let opts = MarkdownOptions::new(&theme).width(Some(30)).ascii(true);
    let rendered = rendered_text(&render_markdown(md, &opts));
    assert!(
        rendered.is_ascii(),
        "ASCII markdown output contained non-ASCII:\n{rendered}"
    );
    insta::assert_snapshot!(rendered, @"
    | Quoted line
    | | Nested quote

    * Outer bullet
      * Inner bullet

    ------------------------------

    +-------+-----+
    | Key   | Val |
    +-------+-----+
    | alpha |   1 |
    +-------+-----+
    ");
}

#[test]
fn extract_code_blocks_returns_empty_when_none_present() {
    assert_eq!(
        extract_code_blocks("Just a paragraph with `inline` code."),
        Vec::new()
    );
}

#[test]
fn render_markdown_code_block_copy_affordance_aligns_and_omits_when_narrow() {
    let theme = Theme::default();
    let rust_md = indoc! {"
        ```rust
        fn main() {}
        ```
    "};

    let wide = render_markdown_with_anchors(
        rust_md,
        &MarkdownOptions::new(&theme)
            .width(Some(24))
            .copy_label(Some("⧉ copy")),
    );
    assert_eq!(line_text(&wide.lines[0]), "╭─ rust           ⧉ copy");
    assert_eq!(
        wide.copy_anchors,
        vec![CodeBlockCopyAnchor {
            block_idx: 0,
            line_idx: 0,
            col_offset: 18,
            width: 6,
            code: "fn main() {}\n".into(),
        }]
    );

    let ascii = render_markdown_with_anchors(
        indoc! {"
            ```
            plain
            ```
        "},
        &MarkdownOptions::new(&theme)
            .width(Some(16))
            .ascii(true)
            .copy_label(Some("copy")),
    );
    assert_eq!(line_text(&ascii.lines[0]), "+-          copy");
    assert_eq!(
        ascii.copy_anchors,
        vec![CodeBlockCopyAnchor {
            block_idx: 0,
            line_idx: 0,
            col_offset: 12,
            width: 4,
            code: "plain\n".into(),
        }]
    );

    // 7 ("╭─ rust") + 2 (min gap) + 6 ("⧉ copy") = 15 > 14 -> omit gracefully.
    let narrow = render_markdown_with_anchors(
        rust_md,
        &MarkdownOptions::new(&theme)
            .width(Some(14))
            .copy_label(Some("⧉ copy")),
    );
    assert_eq!(line_text(&narrow.lines[0]), "╭─ rust");
    assert_eq!(narrow.copy_anchors, Vec::new());

    // Empty fenced blocks and indented code blocks omit the copy affordance.
    let skipped = render_markdown_with_anchors(
        indoc! {"
            ```rust
            ```

                indented
        "},
        &MarkdownOptions::new(&theme)
            .width(Some(30))
            .copy_label(Some("⧉ copy")),
    );
    assert_eq!(line_text(&skipped.lines[0]), "╭─ rust");
    assert_eq!(skipped.copy_anchors, Vec::new());
}

#[test]
fn render_markdown_incremental_copy_anchors_stream_and_invalidate_on_label_change() {
    let theme = Theme::default();
    let chunk1 = indoc! {"
        Intro

        ```rust
        let a = 1;
        ```

    "};
    let full = indoc! {"
        Intro

        ```rust
        let a = 1;
        ```

        ```sh
        echo hi
        ```
    "};
    let mut cache = MarkdownCache::new();
    let opts_unicode = MarkdownOptions::new(&theme)
        .width(Some(24))
        .copy_label(Some("⧉ copy"));
    let streamed_first =
        render_markdown_incremental_with_anchors(&mut cache, chunk1, &opts_unicode);
    assert!(
        cache.cached_len() > 0,
        "first closed code block should commit into cached_prefix"
    );
    assert_eq!(
        streamed_first,
        render_markdown_with_anchors(chunk1, &opts_unicode)
    );

    let streamed_full = render_markdown_incremental_with_anchors(&mut cache, full, &opts_unicode);
    assert_eq!(
        streamed_full,
        render_markdown_with_anchors(full, &opts_unicode)
    );

    let opts_alt_label = MarkdownOptions::new(&theme)
        .width(Some(24))
        .copy_label(Some("cp"));
    let relabeled = render_markdown_incremental_with_anchors(&mut cache, full, &opts_alt_label);
    assert_eq!(
        relabeled,
        render_markdown_with_anchors(full, &opts_alt_label)
    );
}

#[test]
fn apply_copied_feedback_falls_back_to_short_label_or_preserves_original_on_tight_widths() {
    let theme = Theme::default();
    let rust_md = indoc! {"
        ```rust
        fn main() {}
        ```
    "};

    // Width 15: "╭─ rust" (7) + 2 + "⧉ copy" (6) = 15. "✓ copied" (8) needs 16, so fall back to
    // "copied" (6).
    let mut mid = render_markdown_with_anchors(
        rust_md,
        &MarkdownOptions::new(&theme)
            .width(Some(15))
            .copy_label(Some("⧉ copy")),
    );
    super::apply_copied_feedback(&mut mid, 0, "✓ copied", theme.tool.ok);
    assert_eq!(line_text(&mid.lines[0]), "╭─ rust  copied");
    assert_eq!(mid.copy_anchors[0].col_offset, 9);
    assert_eq!(mid.copy_anchors[0].width, 6);

    // Width 13 ASCII: "+- rust" (7) + 2 + "copy" (4) = 13. Neither "+ copied" (8) nor "copied" (6)
    // fits with a gap.
    let mut tight = render_markdown_with_anchors(
        rust_md,
        &MarkdownOptions::new(&theme)
            .width(Some(13))
            .ascii(true)
            .copy_label(Some("copy")),
    );
    super::apply_copied_feedback(&mut tight, 0, "+ copied", theme.tool.ok);
    assert_eq!(line_text(&tight.lines[0]), "+- rust  copy");
    assert_eq!(tight.copy_anchors[0].col_offset, 9);
    assert_eq!(tight.copy_anchors[0].width, 4);
}

#[test]
fn render_markdown_sanitizes_escape_and_control_sequences() {
    let theme = Theme::default();
    let opts = MarkdownOptions::new(&theme);
    let md = indoc! {"
        Hello \x1b]52;c;ZGF0YQ==\x07world\x1b[31m!\x1b[0m\x07

        Inline `\x1b[32m code\x1b[0m\x07` and [link\x1b[31m](https://example.com)

        ```rust\x1b[31m
        fn \x1b]0;pwn\x07main() { 42 }
        ```
    "};

    let lines = render_markdown(md, &opts);
    for line in &lines {
        for span in &line.spans {
            assert!(
                !span.content.chars().any(char::is_control),
                "markdown spans must never contain escape or control characters: {:?}",
                span.content
            );
        }
    }
    let text = rendered_text(&lines);
    assert!(text.contains("Hello world!"));
    assert!(text.contains("code"));
    assert!(text.contains("fn main() { 42 }"));
}

#[test]
fn render_markdown_incremental_matches_full_rendering_for_commonmark_edge_cases() {
    let cases = [
        (
            "multiline setext h1",
            indoc! {"
                Heading line one
                Heading line two
                ===

                Paragraph after heading.
            "},
        ),
        (
            "multiline setext h2",
            indoc! {"
                Subheading one
                Subheading two
                ---

                Trailing text.
            "},
        ),
        (
            "loose bullet list with continuation",
            indoc! {"
                - first item

                  continuation paragraph

                - second item

                After list.
            "},
        ),
        (
            "loose ordered list numbering",
            indoc! {"
                1. first

                1. second

                1. third

                Done.
            "},
        ),
        (
            "four-space indented fence is indented code",
            indoc! {"
                Intro

                    ```rust
                    fn main() {}
                    ```

                After indented block.
            "},
        ),
        (
            "backticks in fence info string are not a fence",
            indoc! {"
                ```foo`bar
                still a paragraph

                ```inline```

                After inline code.
            "},
        ),
        (
            "leading ANSI escapes before fenced code block and loose list",
            indoc! {"
                \x1b[31m```rust
                let a = 1;

                let b = 2;
                ```

                \x1b[32m- first item

                  continued line

                \x1b[33m- second item

                After list.
            "},
        ),
    ];

    assert_incremental_matches_full(&cases);
}

#[test]
fn render_markdown_incremental_matches_full_rendering_for_reference_links_and_html_blocks() {
    let cases = [
        (
            "reference links full and shortcut defined after use",
            indoc! {"
                See [the guide][guide] and [shortcut].

                Another paragraph.

                [guide]: https://example.com/guide
                [shortcut]: https://example.com/shortcut
            "},
        ),
        (
            "reference link defined before use",
            indoc! {"
                [docs]: https://example.com/docs

                Read [the docs][docs] for details.
            "},
        ),
        (
            "reference link with 4-space indented multiline label terminator",
            indoc! {"
                See [multi line][multi
                line].

                [multi
                    line]: https://example.com/multi
            "},
        ),
        (
            "multiline HTML comment with internal blank lines",
            indoc! {"
                Before comment.

                <!--
                first part

                second part
                -->

                After comment.
            "},
        ),
        (
            "multiline HTML raw tag block with internal blank lines",
            indoc! {"
                Intro.

                <pre>
                line one

                line two
                </pre>

                Outro.
            "},
        ),
    ];

    assert_incremental_matches_full(&cases);
}

#[test]
fn render_markdown_incremental_matches_full_rendering_for_container_fenced_code_blocks() {
    let cases = [
        (
            "unordered list inline fence followed by plain fence with blank line",
            indoc! {"
                - ```rust
                  fn first() {}
                  ```

                ```
                let a = 1;

                let b = 2;
                ```

                After.
            "},
        ),
        (
            "ordered list inline fence with 4-space closing fence and internal blank line",
            indoc! {"
                10. ```rust
                    let x = 1;

                    let y = 2;
                    ```

                ```
                let c = 3;

                let d = 4;
                ```

                Done.
            "},
        ),
        (
            "star plus and paren list markers with inline fences",
            indoc! {"
                * ```sh
                  echo one
                  ```

                + ```sh
                  echo two
                  ```

                1) ```sh
                   echo three
                   ```

                Trailing paragraph.
            "},
        ),
        (
            "blockquote fence closed implicitly by blank line before plain fence",
            indoc! {"
                > ```rust
                > let a = 1;

                ```
                let b = 2;

                let c = 3;
                ```

                After blockquote.
            "},
        ),
        (
            "nested blockquote and list inline fence",
            indoc! {"
                > - ```rust
                >   let nested = 1;
                >
                >   let nested_two = 2;
                >   ```

                Outside.
            "},
        ),
        (
            "list marker with tab indent before fence",
            "-\t```\n    code\n  ```\n\nafter\n",
        ),
    ];

    let theme = Theme::default();
    let opts = MarkdownOptions::new(&theme)
        .width(Some(60))
        .copy_label(Some("⧉ copy"));
    for &(name, doc) in &cases {
        for step in [1usize, 3, 7] {
            let mut cache = MarkdownCache::new();
            let mut cursor = 0;
            while cursor < doc.len() {
                let mut next = (cursor + step).min(doc.len());
                while next < doc.len() && !doc.is_char_boundary(next) {
                    next += 1;
                }
                let slice = &doc[..next];
                let incremental =
                    render_markdown_incremental_with_anchors(&mut cache, slice, &opts);
                let expected = render_markdown_with_anchors(slice, &opts);
                assert_eq!(
                    incremental,
                    expected,
                    "{name}: mismatch at step={step}, len={next}/{}\nslice={slice:?}",
                    doc.len()
                );
                cursor = next;
            }
        }
    }
}

fn assert_incremental_matches_full(cases: &[(&str, &str)]) {
    let theme = Theme::default();
    let opts = MarkdownOptions::new(&theme).width(Some(60));
    for &(name, doc) in cases {
        for step in [1usize, 3, 7] {
            let mut cache = MarkdownCache::new();
            let mut cursor = 0;
            while cursor < doc.len() {
                let mut next = (cursor + step).min(doc.len());
                while next < doc.len() && !doc.is_char_boundary(next) {
                    next += 1;
                }
                let slice = &doc[..next];
                let incremental = render_markdown_incremental(&mut cache, slice, &opts);
                let expected = render_markdown(slice, &opts);
                assert_eq!(
                    incremental,
                    expected,
                    "{name}: mismatch at step={step}, len={next}/{}\nslice={slice:?}",
                    doc.len()
                );
                cursor = next;
            }
        }
    }
}

#[test]
fn render_markdown_multi_paragraph_and_nested_lists_use_exact_cumulative_indent() {
    let theme = Theme::default();
    let md = indoc! {"
        10. Tenth item first paragraph.

            Tenth item second paragraph.

            - Nested bullet
              continuation line.

        - [ ] Task first line.

          Task second paragraph.
    "};

    let lines = render_markdown(md, &MarkdownOptions::new(&theme));
    let expected = indoc! {"
        10. Tenth item first paragraph.
            Tenth item second paragraph.
            • Nested bullet
              continuation line.

        • [ ] Task first line.
              Task second paragraph."
    };
    assert_eq!(rendered_text(&lines), expected);
}

#[test]
fn render_inline_markdown_styles_inline_syntax_strips_markers_and_coalesces_spans() {
    let theme = Theme::default();
    let plain_base = theme.message.assistant_body;

    let spans = render_inline_markdown(
        "Check **bold**, *italic*, ~~struck~~, `code`, and [docs](https://example.com).",
        plain_base,
        &theme,
    );

    let plain: String = spans.iter().map(|s| s.content.as_ref()).collect();
    assert_eq!(plain, "Check bold, italic, struck, code, and docs.");

    let bold = spans
        .iter()
        .find(|s| s.content == "bold")
        .expect("bold span");
    assert_eq!(bold.style, plain_base.add_modifier(Modifier::BOLD));

    let italic = spans
        .iter()
        .find(|s| s.content == "italic")
        .expect("italic span");
    assert_eq!(italic.style, plain_base.add_modifier(Modifier::ITALIC));

    let struck = spans
        .iter()
        .find(|s| s.content == "struck")
        .expect("strikethrough span");
    assert_eq!(struck.style, plain_base.add_modifier(Modifier::CROSSED_OUT));

    let inline_code_fg = theme.markdown.inline_code.fg.expect("inline_code theme fg");
    let link_fg = theme.markdown.link.fg.expect("link theme fg");

    let code = spans
        .iter()
        .find(|s| s.content == "code")
        .expect("inline code span");
    assert_eq!(
        code.style,
        plain_base
            .remove_modifier(Modifier::ITALIC)
            .fg(inline_code_fg)
    );

    let link = spans
        .iter()
        .find(|s| s.content == "docs")
        .expect("link span");
    assert_eq!(link.style, plain_base.fg(link_fg));

    let period = spans.last().expect("trailing period span");
    assert_eq!(period.content, ".");
    assert_eq!(period.style, plain_base);

    let thinking_base = theme.message.thinking_body;
    let thinking_spans = render_inline_markdown("run `cargo test` *now*", thinking_base, &theme);

    let thinking_code = thinking_spans
        .iter()
        .find(|s| s.content == "cargo test")
        .expect("thinking inline code span");
    assert_eq!(
        thinking_code.style,
        thinking_base
            .remove_modifier(Modifier::ITALIC)
            .fg(inline_code_fg)
    );
    let trailing = thinking_spans.last().expect("trailing span");
    assert_eq!(
        trailing.content, " now",
        "italic span matching thinking_body style should coalesce with surrounding plain text"
    );

    let heading = render_inline_markdown("## Plan heading", thinking_base, &theme);
    assert_eq!(
        heading,
        vec![Span::styled(
            "Plan heading",
            thinking_base.add_modifier(Modifier::BOLD),
        )]
    );

    let indented = render_inline_markdown("    **bold**", plain_base, &theme);
    assert_eq!(
        indented,
        vec![Span::styled(
            "bold",
            plain_base.add_modifier(Modifier::BOLD)
        )]
    );

    let escaped = render_inline_markdown("\x1b[31m**clean**\x1b[0m a & b", thinking_base, &theme);
    assert_eq!(
        escaped,
        vec![
            Span::styled("clean", thinking_base.add_modifier(Modifier::BOLD)),
            Span::styled(" a & b", thinking_base),
        ],
    );
}

#[test]
fn render_inline_markdown_composes_nested_formatting() {
    let theme = Theme::default();
    let plain_base = theme.message.assistant_body;
    let thinking_base = theme.message.thinking_body;
    let inline_code_fg = theme.markdown.inline_code.fg.expect("inline_code theme fg");
    let link_fg = theme.markdown.link.fg.expect("link theme fg");

    let bold_link =
        render_inline_markdown("**[bold link](https://example.com)**", plain_base, &theme);
    assert_eq!(
        bold_link,
        vec![Span::styled(
            "bold link",
            plain_base.add_modifier(Modifier::BOLD).fg(link_fg),
        )]
    );

    let bold_italic = render_inline_markdown("***both***", plain_base, &theme);
    assert_eq!(
        bold_italic,
        vec![Span::styled(
            "both",
            plain_base.add_modifier(Modifier::BOLD | Modifier::ITALIC),
        )]
    );

    let bold_code_in_thinking =
        render_inline_markdown("**Inspect `Cargo.toml`**", thinking_base, &theme);
    assert_eq!(
        bold_code_in_thinking,
        vec![
            Span::styled("Inspect ", thinking_base.add_modifier(Modifier::BOLD)),
            Span::styled(
                "Cargo.toml",
                thinking_base
                    .add_modifier(Modifier::BOLD)
                    .remove_modifier(Modifier::ITALIC)
                    .fg(inline_code_fg),
            ),
        ]
    );
}

#[test]
fn render_inline_markdown_preserves_html_skips_rules_and_keeps_whitespace_only_spans() {
    let theme = Theme::default();
    let base_style = theme.message.thinking_body;

    let html_cases = [
        ("generic type inline html", "Option<usize>", "Option<usize>"),
        (
            "custom tag inline html",
            "<compaction-summary>",
            "<compaction-summary>",
        ),
        ("block html tag", "<div>", "<div>"),
    ];
    for (label, input, expected) in html_cases {
        let spans = render_inline_markdown(input, base_style, &theme);
        assert_eq!(spans, vec![Span::styled(expected, base_style)], "{label}");
    }

    for (label, input) in [
        ("hyphen rule", "---"),
        ("asterisk rule", "***"),
        ("spaced asterisk rule", "** **"),
    ] {
        let spans = render_inline_markdown(input, base_style, &theme);
        assert_eq!(spans, Vec::new(), "{label}");
    }

    for (label, input) in [
        ("whitespace inline code", "` `"),
        ("whitespace link label", "[ ](https://example.com)"),
    ] {
        let spans = render_inline_markdown(input, base_style, &theme);
        assert!(!spans.is_empty(), "{label}: expected non-empty spans");
        assert!(
            spans
                .iter()
                .all(|s| s.content.chars().all(char::is_whitespace)),
            "{label}: expected only whitespace spans, got {spans:?}"
        );
    }
}

#[test]
fn render_inline_markdown_sanitizes_html_entity_control_characters() {
    let theme = Theme::default();
    let base_style = theme.message.thinking_body;
    let cases = [
        ("osc52 entity", "&#27;]52;c;ZGF0YQ==&#7;", None),
        ("csi entity", concat!("&#x1b;[31m", "red"), Some("red")),
        ("c1 csi entity", "&#x9b;31m", None),
        ("numeric newline entity", "a&#10;b", Some("ab")),
        ("named newline entity", "a&NewLine;b", Some("ab")),
        ("numeric tab entity", "a&#9;b", Some("a    b")),
        ("named tab entity", "a&Tab;b", Some("a    b")),
    ];

    for (label, input, expected) in cases {
        let spans = render_inline_markdown(input, base_style, &theme);

        assert!(
            !spans
                .iter()
                .any(|s| s.content.chars().any(char::is_control)),
            "{label}: spans must not contain control characters: {spans:?}"
        );
        let expected_spans = expected
            .map(|text| vec![Span::styled(text, base_style)])
            .unwrap_or_default();
        assert_eq!(spans, expected_spans, "{label}");
    }
}

fn rendered_text(lines: &[Line<'_>]) -> String {
    lines.iter().map(line_text).collect::<Vec<_>>().join("\n")
}
