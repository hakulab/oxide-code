use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::{CanvasPalette, InputOverlay, SvgOptions, render_buffer_to_svg};

const TEST_CANVAS: CanvasPalette = CanvasPalette {
    bg: "#141218",
    fg: "#e6e0e9",
    chrome_bg: "#1d1b20",
    border: "#49454f",
    title_fg: "#cac4d0",
};

#[test]
fn renders_all_vector_glyphs_and_dim_modifier() {
    let mut buf = Buffer::empty(Rect::new(0, 0, 12, 1));
    let dim_style = Style::default()
        .fg(Color::Rgb(0xaa, 0xbb, 0xcc))
        .add_modifier(Modifier::DIM);
    buf.set_string(0, 0, "│─┌┐└┘├┤┬┴┼▎", dim_style);

    let svg = render(&buf, "glyphs");

    for glyph in ["│", "─", "┌", "┐", "└", "┘", "├", "┤", "┬", "┴", "┼", "▎"]
    {
        assert!(!svg.contains(glyph), "glyph `{glyph}` should be vectorized");
    }
    // Junction horizontal spans: `├┤` (cols 6..=7) and `┬┴┼` (cols 8..=10).
    assert!(
        svg.contains(
            r##"<rect x="67.40" y="54.40" width="9.20" height="1.20" fill="#aabbcc" fill-opacity="0.6"/>"##
        ),
        "expected coalesced horizontal stem for `├┤`:\n{svg}"
    );
    assert!(
        svg.contains(
            r##"<rect x="80.00" y="54.40" width="24.00" height="1.20" fill="#aabbcc" fill-opacity="0.6"/>"##
        ),
        "expected coalesced horizontal bar for `┬┴┼`:\n{svg}"
    );
    // Junction vertical stems: `├` (col 6), `┬` (col 8), `┴` (col 9), `┼` (col 10).
    for expected in [
        r##"<rect x="67.40" y="46.00" width="1.20" height="18.00" fill="#aabbcc" fill-opacity="0.6"/>"##,
        r##"<rect x="83.40" y="54.40" width="1.20" height="9.60" fill="#aabbcc" fill-opacity="0.6"/>"##,
        r##"<rect x="91.40" y="46.00" width="1.20" height="9.60" fill="#aabbcc" fill-opacity="0.6"/>"##,
        r##"<rect x="99.40" y="46.00" width="1.20" height="18.00" fill="#aabbcc" fill-opacity="0.6"/>"##,
    ] {
        assert!(
            svg.contains(expected),
            "missing junction stem {expected}:\n{svg}"
        );
    }
    // LeftQuarterBlock (`▎`) at col 11, row 0: width = CELL_W * 0.25 = 2.00, height = CELL_H = 18.
    assert!(
        svg.contains(
            r##"<rect x="104.00" y="46.00" width="2.00" height="18" fill="#aabbcc" fill-opacity="0.6"/>"##
        ),
        "expected LeftQuarterBlock geometry:\n{svg}"
    );
}

#[test]
fn renders_merged_backgrounds_reversed_modifiers_and_underlined_spaces() {
    let mut buf = Buffer::empty(Rect::new(0, 0, 10, 2));
    let bg_style = Style::default().bg(Color::Rgb(0x22, 0x33, 0x44));
    buf.set_string(0, 0, "ab", bg_style);
    buf.set_string(
        2,
        0,
        "rev",
        Style::default()
            .fg(Color::Rgb(0x11, 0x22, 0x33))
            .bg(Color::Rgb(0xee, 0xff, 0x00))
            .add_modifier(Modifier::REVERSED),
    );
    buf.set_string(0, 1, "it", Style::default().add_modifier(Modifier::ITALIC));
    buf.set_string(
        2,
        1,
        "  ",
        Style::default().add_modifier(Modifier::UNDERLINED),
    );
    buf.set_string(4, 1, "dm", Style::default().add_modifier(Modifier::DIM));

    let svg = render(&buf, "styles");

    insta::assert_snapshot!(svg);
}

#[test]
fn renders_crossed_out_and_combined_underlined_text_decoration() {
    let mut buf = Buffer::empty(Rect::new(0, 0, 12, 1));
    buf.set_string(
        0,
        0,
        "del",
        Style::default().add_modifier(Modifier::CROSSED_OUT),
    );
    buf.set_string(
        4,
        0,
        "both",
        Style::default().add_modifier(Modifier::UNDERLINED | Modifier::CROSSED_OUT),
    );

    let svg = render(&buf, "strike");

    assert!(
        svg.contains(r#"text-decoration="line-through">del</tspan>"#),
        "{svg}"
    );
    assert!(
        svg.contains(r#"text-decoration="underline line-through">both</tspan>"#),
        "{svg}"
    );
}

#[test]
fn resolves_named_ansi_and_indexed_colors() {
    let cases = [
        (Color::Black, "#1c1c1c"),
        (Color::Red, "#e06c75"),
        (Color::Green, "#98c379"),
        (Color::Yellow, "#e5c07b"),
        (Color::Blue, "#61afef"),
        (Color::Magenta, "#c678dd"),
        (Color::Cyan, "#56b6c2"),
        (Color::Gray, "#abb2bf"),
        (Color::DarkGray, "#5c6370"),
        (Color::LightRed, "#f48771"),
        (Color::LightGreen, "#b5e890"),
        (Color::LightYellow, "#f0d399"),
        (Color::LightBlue, "#82c4ff"),
        (Color::LightMagenta, "#d898eb"),
        (Color::LightCyan, "#78d2dc"),
        (Color::White, "#ffffff"),
        (Color::Indexed(1), "#e06c75"),
        (Color::Indexed(16), "#000000"),
        (Color::Indexed(68), "#5f87d7"),
        (Color::Indexed(196), "#ff0000"),
        (Color::Indexed(232), "#080808"),
        (Color::Indexed(255), "#eeeeee"),
    ];
    let width = u16::try_from(cases.len()).expect("color list fits in u16");
    let mut buf = Buffer::empty(Rect::new(0, 0, width, 1));
    for (idx, &(color, _)) in cases.iter().enumerate() {
        let col = u16::try_from(idx).expect("index fits in u16");
        let label = char::from(b'a' + u8::try_from(idx).expect("color index fits in u8"));
        buf.set_string(col, 0, label.to_string(), Style::default().fg(color));
    }

    let svg = render(&buf, "colors");

    for (idx, &(color, hex)) in cases.iter().enumerate() {
        let label = char::from(b'a' + u8::try_from(idx).expect("color index fits in u8"));
        let needle = format!(r#"fill="{hex}">{label}</tspan>"#);
        assert!(
            svg.contains(&needle),
            "expected {color:?} (`{label}`) to resolve to {hex} in:\n{svg}"
        );
    }
}

#[test]
fn escapes_xml_and_handles_wide_characters() {
    let mut buf = Buffer::empty(Rect::new(0, 0, 9, 1));
    buf.set_string(0, 0, r#"<&>"'界a"#, Style::default());
    buf[(8, 0)].set_symbol("");

    let svg = render(&buf, r#"A & B <C> "D" 'E'"#);

    insta::assert_snapshot!(svg);
}

#[test]
fn anchors_every_tspan_to_cell_grid_and_sets_text_length_on_multi_col_runs() {
    let mut buf = Buffer::empty(Rect::new(0, 0, 20, 1));
    buf.set_string(0, 0, "see ", Style::default());
    buf.set_string(
        4,
        0,
        "code",
        Style::default().fg(Color::Rgb(0x88, 0xaa, 0xff)),
    );
    buf.set_string(8, 0, ".", Style::default().add_modifier(Modifier::BOLD));
    buf.set_string(
        11,
        0,
        "gap",
        Style::default().fg(Color::Rgb(0xff, 0x88, 0x44)),
    );
    buf.set_string(14, 0, "│", Style::default());
    buf.set_string(15, 0, "end", Style::default());

    let svg = render(&buf, "tspan-spacing");

    insta::assert_snapshot!(svg);
}

#[test]
fn renders_underlined_spaces_only_row() {
    let mut buf = Buffer::empty(Rect::new(0, 0, 6, 1));
    buf.set_string(
        1,
        0,
        "   ",
        Style::default().add_modifier(Modifier::UNDERLINED),
    );

    let svg = render(&buf, "underlined-spaces");

    assert!(svg.contains(r#"text-decoration="underline">   </tspan>"#));
}

#[test]
fn strips_xml_illegal_control_characters() {
    let mut buf = Buffer::empty(Rect::new(0, 0, 5, 1));
    buf[(0, 0)].set_symbol("a\x00");
    buf[(1, 0)].set_symbol("\x1b");
    buf[(2, 0)].set_symbol("b");
    buf[(3, 0)].set_symbol("\x07");
    buf[(4, 0)].set_symbol("c");

    let svg = render(&buf, "ctrl\x00\ttitle\x1b");

    assert!(!svg.contains('\x00'));
    assert!(!svg.contains('\x1b'));
    assert!(!svg.contains('\x07'));
    assert!(svg.contains("ctrl\ttitle"), "unexpected svg:\n{svg}");
    assert!(svg.contains(">abc</tspan>"), "unexpected svg:\n{svg}");
}

#[test]
fn renders_powerline_and_pill_caps_as_vectors() {
    let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
    let style = Style::default().fg(Color::Rgb(0xb4, 0xbe, 0xfe));
    buf.set_string(0, 0, "\u{e0b0}\u{e0b2}\u{e0b4}\u{e0b6}", style);

    let svg = render(&buf, "powerline-pill-caps");

    for glyph in ["\u{e0b0}", "\u{e0b2}", "\u{e0b4}", "\u{e0b6}"] {
        assert!(!svg.contains(glyph), "glyph `{glyph}` should be vectorized");
    }
    insta::assert_snapshot!(svg);
}

#[test]
fn coalesces_horizontal_and_vertical_box_runs_into_single_segments() {
    let mut buf = Buffer::empty(Rect::new(0, 0, 5, 3));
    let border = Style::default().fg(Color::Rgb(0x72, 0x87, 0xfd));
    buf.set_string(0, 0, "┌───┐", border);
    buf.set_string(0, 1, "│", border);
    buf.set_string(4, 1, "│", border);
    buf.set_string(0, 2, "└───┘", border);

    let svg = render(&buf, "coalesced-box");

    insta::assert_snapshot!(svg);
}

#[test]
fn box_runs_do_not_coalesce_across_color_or_dim_changes() {
    let mut buf = Buffer::empty(Rect::new(0, 0, 3, 1));
    let blue = Style::default().fg(Color::Rgb(0x72, 0x87, 0xfd));
    let red = Style::default().fg(Color::Rgb(0xe0, 0x6c, 0x75));
    buf.set_string(0, 0, "─", blue);
    buf.set_string(1, 0, "─", red);
    buf.set_string(2, 0, "─", red.add_modifier(Modifier::DIM));

    let svg = render(&buf, "split-box-runs");

    assert!(
        svg.contains(r##"<rect x="16.00" y="54.40" width="8.00" height="1.20" fill="#7287fd"/>"##),
        "first segment should not coalesce across color change:\n{svg}"
    );
    assert!(
        svg.contains(r##"<rect x="24.00" y="54.40" width="8.00" height="1.20" fill="#e06c75"/>"##),
        "second segment should not coalesce with DIM neighbor:\n{svg}"
    );
    assert!(
        svg.contains(
            r##"<rect x="32.00" y="54.40" width="8.00" height="1.20" fill="#e06c75" fill-opacity="0.6"/>"##
        ),
        "third DIM segment should remain separate:\n{svg}"
    );
}

#[test]
fn renders_rounded_box_corners_as_vector_paths() {
    let mut buf = Buffer::empty(Rect::new(0, 0, 4, 2));
    let style = Style::default().fg(Color::Rgb(0xb4, 0xbe, 0xfe));
    buf.set_string(0, 0, "╭──╮", style);
    buf.set_string(0, 1, "╰──╯", style.add_modifier(Modifier::DIM));

    let svg = render(&buf, "rounded-box");

    for glyph in ["╭", "╮", "╰", "╯", "─"] {
        assert!(!svg.contains(glyph), "glyph `{glyph}` should be vectorized");
    }
    insta::assert_snapshot!(svg);
}

#[test]
fn cursor_none_emits_no_cursor_rect() {
    let buf = Buffer::empty(Rect::new(0, 0, 10, 2));

    let svg = render_with_cursor(&buf, "no-cursor", None);

    assert!(
        !svg.contains(r#"width="2" height="16.0""#),
        "cursor rect should not be emitted when cursor is None"
    );
}

#[test]
fn cursor_some_emits_beam_rect_at_cell_origin_with_canvas_fg() {
    let buf = Buffer::empty(Rect::new(0, 0, 10, 3));

    let svg = render_with_cursor(&buf, "with-cursor", Some((4, 2)));

    let expected = r##"    <rect x="48.0" y="83.0" width="2" height="16.0" fill="#e6e0e9"/>"##;
    assert!(
        svg.contains(expected),
        "expected cursor beam rect `{expected}` in SVG:\n{svg}"
    );
}

#[test]
fn cursor_out_of_bounds_is_skipped() {
    let buf = Buffer::empty(Rect::new(0, 0, 5, 2));

    for oob in [(5, 0), (0, 2), (5, 2), (99, 99)] {
        let svg = render_with_cursor(&buf, "oob-cursor", Some(oob));
        assert!(
            !svg.contains(r#"width="2" height="16.0""#),
            "out-of-bounds cursor {oob:?} should be skipped"
        );
    }
}

#[test]
fn overlay_keycap_geometry_escaping_empty_label_and_clamping() {
    // Canvas width = 40*8 + 32 = 352.0, height = 34 + 12*18 + 24 = 274.
    // badge_y = 274 - 122 = 152.0, and a single 1-char key uses KEYCAP_MIN_W (26.0), so
    // badge_w = 20.0 + 26.0 = 46.0 and centered badge_x = (352.0 - 46.0) / 2.0 = 153.0.
    let buf = Buffer::empty(Rect::new(0, 0, 40, 12));
    let single = render_with_overlay(&buf, "key", Some(InputOverlay::key("↓")));
    assert!(
        single.contains(
            r##"<rect x="153.0" y="152.0" width="46.0" height="34.0" rx="10" ry="10" fill="#181825" fill-opacity="0.92" stroke="#585b70" stroke-width="1.2"/>"##
        ),
        "expected centered floating pill rect:\n{single}"
    );
    assert!(
        single.contains(
            r##"<rect x="163.0" y="157.5" width="26.0" height="22.0" rx="5" ry="5" fill="#313244" stroke="#7f849c" stroke-width="1"/>"##
        ),
        "expected min-width keycap rect:\n{single}"
    );
    assert!(single.contains(">↓</text>"), "{single}");
    assert!(
        !single.contains("<filter"),
        "overlay must not emit SVG filters"
    );
    assert_eq!(
        render_with_overlay(&buf, "key", Some(InputOverlay::key("↓").with_label(""))),
        single,
        "empty label must match label: None"
    );

    // Chord: "Ctrl" (4*7.6 + 16 = 46.4) + sep (14.0) + "O" (min 26.0) = 86.4.
    // Label "Expand" (6*7.6 = 45.6) + gap (9.0) = 54.6, giving badge_w = 20.0 + 86.4 + 54.6 = 161.0
    // and badge_x = (352.0 - 161.0) / 2.0 = 95.5.
    let chord = render_with_overlay(
        &buf,
        "chord",
        Some(InputOverlay::chord(["Ctrl", "O"]).with_label("Expand")),
    );
    assert!(
        chord.contains(r#"<rect x="95.5" y="152.0" width="161.0" height="34.0""#),
        "expected exact centered chord pill geometry:\n{chord}"
    );
    assert!(chord.contains(">Ctrl</text>"), "{chord}");
    assert!(
        chord.contains(
            r##"<text x="158.9" y="173.0" fill="#a6adc8" font-size="12" text-anchor="middle">+</text>"##
        ),
        "expected chord separator at x=158.9:\n{chord}"
    );
    assert!(
        chord.contains(
            r##"<text x="178.9" y="173.0" fill="#cdd6f4" font-size="12.5" font-weight="bold" text-anchor="middle">O</text>"##
        ),
        "expected second keycap text at x=178.9:\n{chord}"
    );
    assert!(
        chord.contains(
            r##"<text x="200.9" y="173.0" fill="#bac2de" font-size="12" text-anchor="start">Expand</text>"##
        ),
        "expected chord label at x=200.9:\n{chord}"
    );

    // XML escaping on both keycap text and label
    let escaped = render_with_overlay(
        &buf,
        "esc",
        Some(InputOverlay::key("<Esc>&").with_label("Run <diff> & \"ok\"")),
    );
    assert!(escaped.contains(">&lt;Esc&gt;&amp;</text>"), "{escaped}");
    assert!(
        escaped.contains(">Run &lt;diff&gt; &amp; &quot;ok&quot;</text>"),
        "{escaped}"
    );

    // Narrow / short buffer clamps badge_x to BADGE_MARGIN_X (12.0) and badge_y to min_y (42.0).
    let narrow = Buffer::empty(Rect::new(0, 0, 8, 2));
    let clamped = render_with_overlay(
        &narrow,
        "narrow",
        Some(InputOverlay::chord(["Ctrl", "Shift", "P"]).with_label("Command palette")),
    );
    assert!(
        clamped.contains(r#"<rect x="12.0" y="42.0""#),
        "narrow / short buffer should clamp badge to (12.0, 42.0):\n{clamped}"
    );

    let empty = render_with_overlay(&buf, "empty", Some(InputOverlay::chord::<[&str; 0], _>([])));
    assert_eq!(empty, render(&buf, "empty"));
}

#[test]
fn overlay_mouse_click_anchors_clamps_escapes_and_handles_no_label() {
    let buf = Buffer::empty(Rect::new(0, 0, 20, 6));
    let no_label = render_with_overlay(&buf, "click", Some(InputOverlay::click(4, 2)));
    // col 4: 16 + 4*8 + 4 = 52.0, row 2: 34 + 12 + 2*18 + 9 = 91.0
    assert!(
        no_label.contains(r#"<circle cx="52.0" cy="91.0" r="14.0""#),
        "expected outer ripple at cell center (52.0, 91.0):\n{no_label}"
    );
    assert!(
        no_label.contains(r#"<circle cx="52.0" cy="91.0" r="7.5""#),
        "expected inner ripple at cell center (52.0, 91.0):\n{no_label}"
    );
    assert!(
        no_label.contains(r#"transform="translate(52.0,91.0)""#),
        "expected pointer cursor at cell center:\n{no_label}"
    );
    assert!(
        !no_label.contains(r#"font-size="10.5""#),
        "label: None must not emit a label pill:\n{no_label}"
    );
    assert_eq!(
        render_with_overlay(
            &buf,
            "click",
            Some(InputOverlay::click(4, 2).with_label("")),
        ),
        no_label,
        "empty mouse click label must match label: None"
    );

    // Interior click places the label pill directly at (cx + 14.0, cy + 10.0) without clamping.
    // Pill width = 5*6.5 + 14 = 46.5, pill_x = 52.0 + 14.0 = 66.0, pill_y = 91.0 + 10.0 = 101.0.
    let interior = render_with_overlay(
        &buf,
        "interior-click",
        Some(InputOverlay::click(4, 2).with_label("Click")),
    );
    assert!(
        interior.contains(r#"<rect x="66.0" y="101.0" width="46.5" height="20.0""#),
        "expected unclamped interior label pill at (66.0, 101.0):\n{interior}"
    );

    let escaped = render_with_overlay(
        &buf,
        "click-esc",
        Some(InputOverlay::click(4, 2).with_label("Open <tab> & 'go'")),
    );
    assert!(
        escaped.contains(">Open &lt;tab&gt; &amp; &#39;go&#39;</text>"),
        "{escaped}"
    );

    // Click near bottom-right corner should clamp the label pill inside canvas bounds.
    let corner = render_with_overlay(
        &buf,
        "corner-click",
        Some(InputOverlay::click(19, 5).with_label("Context Tab")),
    );
    assert!(corner.contains(">Context Tab</text>"), "{corner}");
    // Canvas width = 20*8 + 32 = 192.0, height = 34 + 6*18 + 24 = 166.
    // Pill width = 11*6.5 + 14 = 85.5, so max_x = 192.0 - 85.5 - 8.0 = 98.5.
    // Pill height = 20.0, so max_y = 166 - 20 - 6 = 140.0.
    assert!(
        corner.contains(r#"<rect x="98.5" y="140.0" width="85.5" height="20.0""#),
        "expected clamped label pill at (98.5, 140.0):\n{corner}"
    );

    // Narrow buffer with a wider label clamps pill_x to CLICK_PILL_MARGIN_X (8.0).
    let narrow = Buffer::empty(Rect::new(0, 0, 8, 2));
    let narrow_click = render_with_overlay(
        &narrow,
        "narrow-click",
        Some(InputOverlay::click(4, 1).with_label("Long click label")),
    );
    assert!(
        narrow_click.contains(r#"<rect x="8.0""#),
        "expected narrow-buffer label pill clamped to x=8.0:\n{narrow_click}"
    );
}

#[test]
fn overlay_mouse_click_out_of_bounds_is_skipped() {
    let buf = Buffer::empty(Rect::new(0, 0, 10, 4));
    let baseline = render(&buf, "oob-click");

    for (col, row) in [(10, 0), (0, 4), (10, 4), (99, 99)] {
        let svg = render_with_overlay(&buf, "oob-click", Some(InputOverlay::click(col, row)));
        assert_eq!(
            svg, baseline,
            "out-of-bounds click ({col}, {row}) should be skipped"
        );
    }
}

fn render(buf: &Buffer, title: &str) -> String {
    render_with_options(buf, title, None, None)
}

fn render_with_cursor(buf: &Buffer, title: &str, cursor: Option<(u16, u16)>) -> String {
    render_with_options(buf, title, cursor, None)
}

fn render_with_overlay(buf: &Buffer, title: &str, overlay: Option<InputOverlay>) -> String {
    render_with_options(buf, title, None, overlay)
}

fn render_with_options(
    buf: &Buffer,
    title: &str,
    cursor: Option<(u16, u16)>,
    overlay: Option<InputOverlay>,
) -> String {
    render_buffer_to_svg(
        buf,
        &SvgOptions {
            title: title.to_owned(),
            canvas: TEST_CANVAS,
            cursor,
            overlay,
        },
    )
}
