use std::collections::BTreeMap;

use serde_json::Value;
use unicode_width::UnicodeWidthStr as _;

use super::render_statusline_line;
use crate::color::{Color, Modifiers, parse_ansi_spans};
use crate::config::{SegmentStyle, StatusLineConfig, StatusLineStyle, StatusSegment};
use crate::protocol::{
    ContextInput, GlyphsInput, ModelInput, StatusLineInput, ThemeInput, ThemeStyle,
};

pub(super) fn sample_input() -> StatusLineInput {
    StatusLineInput {
        cwd: String::new(),
        model: ModelInput {
            id: "claude-sonnet-5-5".to_owned(),
            display_name: Some("Sonnet 5.5".to_owned()),
        },
        context: ContextInput {
            used_tokens: 42_000,
            window_size: Some(200_000),
        },
        status: "idle".to_owned(),
        width: 50,
        expanded: true,
        theme: ThemeInput::default(),
        glyphs: GlyphsInput::default(),
        config: Value::Null,
    }
}

pub(super) fn strip_ansi(s: &str) -> String {
    parse_ansi_spans(s)
        .into_iter()
        .map(|span| span.text)
        .collect()
}

pub(super) fn assert_no_pua_chrome(text: &str) {
    for glyph in ['\u{e0b0}', '\u{e0b2}', '\u{e0b4}', '\u{e0b6}'] {
        assert!(
            !text.contains(glyph),
            "unexpected Nerd Font PUA glyph U+{:04X} in {text:?}",
            u32::from(glyph)
        );
    }
}

#[test]
fn three_layer_color_overrides_and_wcag_contrast_fg() {
    let mut input = sample_input();
    input.expanded = false;
    input.theme.model = Some(ThemeStyle {
        bg: Some("#11111b".to_owned()),
        italic: Some(true),
        ..ThemeStyle::default()
    });

    let cfg_layer2 = StatusLineConfig::with_segments(vec![StatusSegment::Model], vec![]);
    let line_layer2 = render_statusline_line(&cfg_layer2, &input, &BTreeMap::new());
    let spans_layer2 = parse_ansi_spans(&line_layer2);
    let model_span = spans_layer2
        .iter()
        .find(|s| s.text == "Sonnet 5.5")
        .expect("model span");
    assert_eq!(model_span.style.bg, Some(Color::Rgb(0x11, 0x11, 0x1b)));
    assert_eq!(model_span.style.fg, Some(Color::Rgb(0xef, 0xf1, 0xf5)));
    assert!(model_span.style.add_modifier.contains(Modifiers::ITALIC));

    let cfg_layer3 = StatusLineConfig::with_segments(
        vec![StatusSegment::Model.with_style(SegmentStyle {
            bg: Some("#f9e2af".to_owned()),
            bold: Some(false),
            ..SegmentStyle::default()
        })],
        vec![],
    );
    let line_layer3 = render_statusline_line(&cfg_layer3, &input, &BTreeMap::new());
    let spans_layer3 = parse_ansi_spans(&line_layer3);
    let model_span3 = spans_layer3
        .iter()
        .find(|s| s.text == "Sonnet 5.5")
        .expect("model span");
    assert_eq!(model_span3.style.bg, Some(Color::Rgb(0xf9, 0xe2, 0xaf)));
    assert_eq!(model_span3.style.fg, Some(Color::Rgb(0x1e, 0x1e, 0x2e)));
    assert!(!model_span3.style.add_modifier.contains(Modifiers::BOLD));
    assert!(model_span3.style.add_modifier.contains(Modifiers::ITALIC));
}

#[test]
fn narrow_width_hides_whole_segments_in_default_priority_order() {
    let cmd = vec!["git".to_owned(), "branch".to_owned()];
    let mut outputs = BTreeMap::new();
    outputs.insert(cmd.clone(), "main".to_owned());

    let cfg = StatusLineConfig::with_segments(
        vec![
            StatusSegment::Model,
            StatusSegment::Status,
            StatusSegment::Context,
            StatusSegment::Command(cmd),
        ],
        vec![StatusSegment::Expanded],
    )
    .with_style(StatusLineStyle::Plain);

    let mut input = sample_input();
    input.model.display_name = Some("Sonnet 5.5".to_owned());
    input.status = "tool:bash".to_owned();

    let render_at = |width: u16| -> String {
        let mut framed = input.clone();
        framed.width = width;
        let plain = strip_ansi(&render_statusline_line(&cfg, &framed, &outputs));
        assert_eq!(plain.width(), usize::from(width));
        plain
    };

    // All 5 segments fit: " Sonnet 5.5 · bash · Ctx: 21% · main  expanded " = 47 cols.
    let full = render_at(47);
    assert!(full.contains("Sonnet 5.5"));
    assert!(full.contains("bash"));
    assert!(full.contains("Ctx: 21%"));
    assert!(full.contains("main"));
    assert!(full.contains("expanded"));

    // 1. Expanded (10) hides first.
    let no_expanded = render_at(46);
    assert!(!no_expanded.contains("expanded"));
    assert!(no_expanded.contains("main"));
    assert!(no_expanded.contains("Ctx: 21%"));
    assert!(no_expanded.contains("bash"));
    assert!(no_expanded.contains("Sonnet 5.5"));

    // 2. Command (40) hides next (" Sonnet 5.5 · bash · Ctx: 21% · main " = 37 cols).
    let no_command = render_at(36);
    assert!(!no_command.contains("main"));
    assert!(no_command.contains("Ctx: 21%"));
    assert!(no_command.contains("bash"));
    assert!(no_command.contains("Sonnet 5.5"));

    // 3. Context (50) hides next (" Sonnet 5.5 · bash · Ctx: 21% " = 30 cols).
    let no_context = render_at(29);
    assert!(!no_context.contains("Ctx: 21%"));
    assert!(no_context.contains("bash"));
    assert!(no_context.contains("Sonnet 5.5"));

    // 4. Status (60) hides next (" Sonnet 5.5 · bash " = 19 cols).
    let model_only = render_at(18);
    assert!(!model_only.contains("bash"));
    assert!(model_only.contains("Sonnet 5.5"));
    assert!(!model_only.contains('…'));

    // 5. Last remaining segment (Model, 100) truncates when it alone overflows (" Sonnet 5.5 " = 12 cols).
    let truncated = render_at(10);
    assert!(truncated.contains('…'));
    assert!(truncated.trim().starts_with("Sonnet"));
}

#[test]
fn custom_priority_overrides_defaults_and_crosses_sides() {
    let cmd = vec!["git".to_owned(), "branch".to_owned()];
    let mut outputs = BTreeMap::new();
    outputs.insert(cmd.clone(), "feat".to_owned());

    let cfg = StatusLineConfig::with_segments(
        vec![StatusSegment::Model, StatusSegment::Context],
        vec![
            StatusSegment::Command(cmd).with_priority(80),
            StatusSegment::Expanded.with_priority(120),
        ],
    )
    .with_style(StatusLineStyle::Plain);

    let mut input = sample_input();
    input.model.display_name = Some("Sonnet".to_owned());

    let render_at = |width: u16| -> String {
        let mut framed = input.clone();
        framed.width = width;
        let plain = strip_ansi(&render_statusline_line(&cfg, &framed, &outputs));
        assert_eq!(plain.width(), usize::from(width));
        plain
    };

    // Full: " Sonnet · Ctx: 21%  feat · expanded " = 36 cols.
    let full = render_at(36);
    assert!(full.contains("Sonnet"));
    assert!(full.contains("Ctx: 21%"));
    assert!(full.contains("feat"));
    assert!(full.contains("expanded"));

    // Context (50, left) hides before right-side Command (80) and Expanded (120).
    let no_context = render_at(35);
    assert!(!no_context.contains("Ctx: 21%"));
    assert!(no_context.contains("Sonnet"));
    assert!(no_context.contains("feat"));
    assert!(no_context.contains("expanded"));

    // Command (80, right) hides next (" Sonnet  feat · expanded " = 25 cols).
    let model_and_expanded = render_at(24);
    assert!(!model_and_expanded.contains("feat"));
    assert!(model_and_expanded.contains("Sonnet"));
    assert!(model_and_expanded.contains("expanded"));

    // Model (100, left) hides before Expanded (120, right) (" Sonnet  expanded " = 18 cols).
    let expanded_only = render_at(17);
    assert!(!expanded_only.contains("Sonnet"));
    assert!(expanded_only.contains("expanded"));
}

#[test]
fn equal_priority_breaks_ties_right_before_left_then_rightmost_first() {
    let cmd_a = vec!["a".to_owned()];
    let cmd_b = vec!["b".to_owned()];
    let cmd_c = vec!["c".to_owned()];
    let cmd_d = vec!["d".to_owned()];
    let mut outputs = BTreeMap::new();
    outputs.insert(cmd_a.clone(), "AAAA".to_owned());
    outputs.insert(cmd_b.clone(), "BBBB".to_owned());
    outputs.insert(cmd_c.clone(), "CCCC".to_owned());
    outputs.insert(cmd_d.clone(), "DDDD".to_owned());

    let cfg = StatusLineConfig::with_segments(
        vec![
            StatusSegment::Command(cmd_a).with_priority(50),
            StatusSegment::Command(cmd_b).with_priority(50),
        ],
        vec![
            StatusSegment::Command(cmd_c).with_priority(50),
            StatusSegment::Command(cmd_d).with_priority(50),
        ],
    )
    .with_style(StatusLineStyle::Plain);

    let input = sample_input();
    let render_at = |width: u16| -> String {
        let mut framed = input.clone();
        framed.width = width;
        let plain = strip_ansi(&render_statusline_line(&cfg, &framed, &outputs));
        assert_eq!(plain.width(), usize::from(width));
        plain
    };

    // Full: " AAAA · BBBB  CCCC · DDDD " = 26 cols.
    let full = render_at(26);
    assert!(full.contains("AAAA") && full.contains("BBBB"));
    assert!(full.contains("CCCC") && full.contains("DDDD"));

    // Rightmost on right (DDDD) hides first.
    let drop_d = render_at(25);
    assert!(drop_d.contains("AAAA") && drop_d.contains("BBBB") && drop_d.contains("CCCC"));
    assert!(!drop_d.contains("DDDD"));

    // Remaining on right (CCCC) hides second (" AAAA · BBBB  CCCC " = 19 cols).
    let drop_c = render_at(18);
    assert!(drop_c.contains("AAAA") && drop_c.contains("BBBB"));
    assert!(!drop_c.contains("CCCC"));

    // Rightmost on left (BBBB) hides third (" AAAA · BBBB " = 13 cols).
    let drop_b = render_at(12);
    assert!(drop_b.contains("AAAA"));
    assert!(!drop_b.contains("BBBB"));
}

#[test]
fn tiny_widths_never_exceed_budget_across_styles() {
    let outputs = BTreeMap::new();
    for style in [
        StatusLineStyle::Plain,
        StatusLineStyle::Pill,
        StatusLineStyle::Powerline,
    ] {
        let cfg = StatusLineConfig::default().with_style(style);
        for (ascii, nerd) in [(false, false), (false, true), (true, false), (true, true)] {
            for width in [0_u16, 1, 2, 3, 4, 15, 25, 40] {
                let mut input = sample_input();
                input.width = width;
                input.glyphs.ascii = ascii;
                input.glyphs.nerd = nerd;
                let plain = strip_ansi(&render_statusline_line(&cfg, &input, &outputs));
                if ascii || !nerd {
                    assert_no_pua_chrome(&plain);
                }
                assert!(
                    plain.width() <= usize::from(width),
                    "style={style:?} ascii={ascii} nerd={nerd} width={width} produced {plain:?} (w={})",
                    plain.width()
                );
                if matches!(style, StatusLineStyle::Plain | StatusLineStyle::Powerline) {
                    assert_eq!(
                        plain.width(),
                        usize::from(width),
                        "style={style:?} ascii={ascii} nerd={nerd} width={width} should pad to full row: {plain:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn ansi_command_segment_preserves_embedded_colors_unless_overridden() {
    let cmd = vec!["git".to_owned(), "status".to_owned()];
    let mut outputs = BTreeMap::new();
    outputs.insert(
        cmd.clone(),
        concat!("\x1b[32m", "main", "\x1b[0m \x1b[33m*1\x1b[0m").to_owned(),
    );

    let cfg = StatusLineConfig::with_segments(vec![StatusSegment::Command(cmd.clone())], vec![]);
    let line = render_statusline_line(&cfg, &sample_input(), &outputs);
    let spans = parse_ansi_spans(&line);
    let main_span = spans.iter().find(|s| s.text == "main").expect("main span");
    let dirty_span = spans.iter().find(|s| s.text == "*1").expect("dirty span");
    assert_eq!(main_span.style.fg, Some(Color::Green));
    assert_eq!(dirty_span.style.fg, Some(Color::Yellow));

    let cfg_override = StatusLineConfig::with_segments(
        vec![StatusSegment::Command(cmd).with_style(SegmentStyle {
            fg: Some("#ffffff".to_owned()),
            ..SegmentStyle::default()
        })],
        vec![],
    );
    let line_override = render_statusline_line(&cfg_override, &sample_input(), &outputs);
    let spans_override = parse_ansi_spans(&line_override);
    let combined = spans_override
        .iter()
        .find(|s| s.text == "main *1")
        .expect("overridden command span");
    assert_eq!(combined.style.fg, Some(Color::Rgb(0xff, 0xff, 0xff)));
}
