use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::{CanvasPalette, SvgOptions, render_buffer_to_svg};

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

    assert!(svg.contains(r##"fill="#aabbcc" fill-opacity="0.6""##));
    for glyph in ["│", "─", "┌", "┐", "└", "┘", "├", "┤", "┬", "┴", "┼", "▎"]
    {
        assert!(!svg.contains(glyph), "glyph `{glyph}` should be vectorized");
    }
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
    let colors = [
        Color::Black,
        Color::Red,
        Color::Green,
        Color::Yellow,
        Color::Blue,
        Color::Magenta,
        Color::Cyan,
        Color::Gray,
        Color::DarkGray,
        Color::LightRed,
        Color::LightGreen,
        Color::LightYellow,
        Color::LightBlue,
        Color::LightMagenta,
        Color::LightCyan,
        Color::White,
        Color::Indexed(1),
        Color::Indexed(16),
        Color::Indexed(196),
        Color::Indexed(232),
        Color::Indexed(255),
    ];
    let width = u16::try_from(colors.len()).expect("color list fits in u16");
    let mut buf = Buffer::empty(Rect::new(0, 0, width, 1));
    for (idx, color) in colors.into_iter().enumerate() {
        let col = u16::try_from(idx).expect("index fits in u16");
        buf.set_string(col, 0, "x", Style::default().fg(color));
    }

    let svg = render(&buf, "colors");

    assert!(svg.contains(r##"fill="#e06c75""##));
    assert!(svg.contains(r##"fill="#000000""##));
    assert!(svg.contains(r##"fill="#ff0000""##));
    assert!(svg.contains(r##"fill="#080808""##));
    assert!(svg.contains(r##"fill="#eeeeee""##));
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

fn render(buf: &Buffer, title: &str) -> String {
    render_with_cursor(buf, title, None)
}

fn render_with_cursor(buf: &Buffer, title: &str, cursor: Option<(u16, u16)>) -> String {
    render_buffer_to_svg(
        buf,
        &SvgOptions {
            title: title.to_owned(),
            canvas: TEST_CANVAS,
            cursor,
        },
    )
}
