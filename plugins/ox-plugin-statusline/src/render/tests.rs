use std::collections::BTreeMap;

use insta::assert_snapshot;
use serde_json::Value;
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use super::{render_statusline_line, render_statusline_output};
use crate::color::{AnsiColor, Color, Effects, parse_ansi_spans, rgb};
use crate::config::{StatusLineConfig, StatusLineStyle, StatusSegment};
use crate::protocol::{
    ContextInput, GlyphsInput, HitRegionAction, ModelInput, StatusLineInput, SurfaceHitRegion,
    ThemeInput, ThemeStyle,
};

pub(super) fn sample_input() -> StatusLineInput {
    StatusLineInput {
        cwd: String::new(),
        model: ModelInput {
            id: "test-model".to_owned(),
            display_name: Some("Test Model".to_owned()),
        },
        reasoning_effort: None,
        context: ContextInput {
            used_tokens: 42_000,
            window_size: Some(200_000),
        },
        cost_usd: None,
        output_tokens_per_sec: None,
        status: "idle".to_owned(),
        active_tasks: None,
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
        let code = u32::from(glyph);
        assert!(
            !text.contains(glyph),
            "unexpected Nerd Font PUA glyph U+{code:04X} in {text:?}"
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

    let cfg_layer2 = StatusLineConfig::with_segments(vec![StatusSegment::model()], vec![]);
    let line_layer2 = render_statusline_line(&cfg_layer2, &input, &BTreeMap::new());
    let spans_layer2 = parse_ansi_spans(&line_layer2);
    let model_span = spans_layer2
        .iter()
        .find(|s| s.text == "Test Model")
        .expect("model span");
    assert_eq!(model_span.style.bg, Some(rgb(0x11, 0x11, 0x1b)));
    assert_eq!(model_span.style.fg, Some(rgb(0xef, 0xf1, 0xf5)));
    assert!(model_span.style.add_effects.contains(Effects::ITALIC));

    let cfg_layer3 = StatusLineConfig::with_segments(
        vec![StatusSegment::model().with_style(ThemeStyle {
            bg: Some("#f9e2af".to_owned()),
            bold: Some(false),
            ..ThemeStyle::default()
        })],
        vec![],
    );
    let line_layer3 = render_statusline_line(&cfg_layer3, &input, &BTreeMap::new());
    let spans_layer3 = parse_ansi_spans(&line_layer3);
    let model_span3 = spans_layer3
        .iter()
        .find(|s| s.text == "Test Model")
        .expect("model span");
    assert_eq!(model_span3.style.bg, Some(rgb(0xf9, 0xe2, 0xaf)));
    assert_eq!(model_span3.style.fg, Some(rgb(0x1e, 0x1e, 0x2e)));
    assert!(!model_span3.style.add_effects.contains(Effects::BOLD));
    assert!(model_span3.style.add_effects.contains(Effects::ITALIC));
}

#[test]
fn narrow_width_hides_whole_segments_in_default_priority_order() {
    let cmd = vec!["git".to_owned(), "branch".to_owned()];
    let mut outputs = BTreeMap::new();
    outputs.insert(cmd.clone(), "main".to_owned());

    let cfg = StatusLineConfig::with_segments(
        vec![
            StatusSegment::model(),
            StatusSegment::status(),
            StatusSegment::context(),
            StatusSegment::command_segment(cmd),
        ],
        vec![StatusSegment::expanded()],
    )
    .with_style(StatusLineStyle::Plain);

    let mut input = sample_input();
    input.status = "tool:bash".to_owned();

    let matrix = [47_u16, 46, 36, 29, 18, 10]
        .into_iter()
        .map(|width| {
            let mut framed = input.clone();
            framed.width = width;
            let plain = strip_ansi(&render_statusline_line(&cfg, &framed, &outputs));
            assert_eq!(plain.width(), usize::from(width));
            format!("{width:2}: |{plain}|")
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert_snapshot!(
        matrix,
        @"
    47: | Test Model · bash · Ctx: 21% · main  expanded |
    46: | Test Model · bash · Ctx: 21% · main          |
    36: | Test Model · bash · Ctx: 21%       |
    29: | Test Model · bash           |
    18: | Test Model       |
    10: | Test Mo… |
    "
    );
}

#[test]
fn custom_priority_overrides_defaults_and_crosses_sides() {
    let cmd = vec!["git".to_owned(), "branch".to_owned()];
    let mut outputs = BTreeMap::new();
    outputs.insert(cmd.clone(), "feat".to_owned());

    let cfg = StatusLineConfig::with_segments(
        vec![StatusSegment::model(), StatusSegment::context()],
        vec![
            StatusSegment::command_segment(cmd).with_priority(80),
            StatusSegment::expanded().with_priority(120),
        ],
    )
    .with_style(StatusLineStyle::Plain);

    let mut input = sample_input();
    input.model.display_name = Some("ModelA".to_owned());

    let matrix = [36_u16, 35, 24, 17]
        .into_iter()
        .map(|width| {
            let mut framed = input.clone();
            framed.width = width;
            let plain = strip_ansi(&render_statusline_line(&cfg, &framed, &outputs));
            assert_eq!(plain.width(), usize::from(width));
            format!("{width:2}: |{plain}|")
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert_snapshot!(
        matrix,
        @"
    36: | ModelA · Ctx: 21%  feat · expanded |
    35: | ModelA            feat · expanded |
    24: | ModelA        expanded |
    17: |        expanded |
    "
    );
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
            StatusSegment::command_segment(cmd_a).with_priority(50),
            StatusSegment::command_segment(cmd_b).with_priority(50),
        ],
        vec![
            StatusSegment::command_segment(cmd_c).with_priority(50),
            StatusSegment::command_segment(cmd_d).with_priority(50),
        ],
    )
    .with_style(StatusLineStyle::Plain);

    let input = sample_input();
    let matrix = [26_u16, 25, 18, 12]
        .into_iter()
        .map(|width| {
            let mut framed = input.clone();
            framed.width = width;
            let plain = strip_ansi(&render_statusline_line(&cfg, &framed, &outputs));
            assert_eq!(plain.width(), usize::from(width));
            format!("{width:2}: |{plain}|")
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert_snapshot!(
        matrix,
        @"
    26: | AAAA · BBBB  CCCC · DDDD |
    25: | AAAA · BBBB        CCCC |
    18: | AAAA · BBBB      |
    12: | AAAA       |
    "
    );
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
                let plain_width = plain.width();
                assert!(
                    plain_width <= usize::from(width),
                    "style={style:?} ascii={ascii} nerd={nerd} width={width} produced {plain:?} (w={plain_width})"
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

    let cfg =
        StatusLineConfig::with_segments(vec![StatusSegment::command_segment(cmd.clone())], vec![]);
    let line = render_statusline_line(&cfg, &sample_input(), &outputs);
    let spans = parse_ansi_spans(&line);
    let main_span = spans.iter().find(|s| s.text == "main").expect("main span");
    let dirty_span = spans.iter().find(|s| s.text == "*1").expect("dirty span");
    assert_eq!(main_span.style.fg, Some(Color::Ansi(AnsiColor::Green)));
    assert_eq!(dirty_span.style.fg, Some(Color::Ansi(AnsiColor::Yellow)));

    let cfg_override = StatusLineConfig::with_segments(
        vec![StatusSegment::command_segment(cmd).with_style(ThemeStyle {
            fg: Some("#ffffff".to_owned()),
            ..ThemeStyle::default()
        })],
        vec![],
    );
    let line_override = render_statusline_line(&cfg_override, &sample_input(), &outputs);
    let spans_override = parse_ansi_spans(&line_override);
    let combined = spans_override
        .iter()
        .find(|s| s.text == "main *1")
        .expect("overridden command span");
    assert_eq!(combined.style.fg, Some(rgb(0xff, 0xff, 0xff)));
}

#[test]
fn default_right_segments_omit_status_even_when_busy() {
    let cfg = StatusLineConfig::default().with_style(StatusLineStyle::Plain);
    let mut input = sample_input();
    input.width = 60;
    input.status = "tool:bash".to_owned();

    let busy = strip_ansi(&render_statusline_line(&cfg, &input, &BTreeMap::new()));
    assert!(
        !busy.contains("bash") && busy.ends_with(" expanded "),
        "expected default right segments to omit status while keeping expanded: {busy:?}"
    );
}

#[test]
fn explicit_status_segment_renders_before_expanded_when_busy() {
    let cfg = StatusLineConfig::with_segments(
        vec![StatusSegment::model(), StatusSegment::context()],
        vec![StatusSegment::status(), StatusSegment::expanded()],
    )
    .with_style(StatusLineStyle::Plain);
    let mut input = sample_input();
    input.width = 60;
    input.status = "tool:bash".to_owned();

    let busy = strip_ansi(&render_statusline_line(&cfg, &input, &BTreeMap::new()));
    assert!(
        busy.ends_with("bash · expanded "),
        "expected explicit right segments to render status before expanded: {busy:?}"
    );

    input.status = "idle".to_owned();
    let idle = strip_ansi(&render_statusline_line(&cfg, &input, &BTreeMap::new()));
    assert!(
        !idle.contains("bash") && idle.ends_with(" expanded "),
        "expected idle status to stay hidden while keeping expanded: {idle:?}"
    );
}

#[test]
fn context_hit_region_matches_rendered_columns_across_styles_and_sides() {
    let pill_cfg = StatusLineConfig::default();
    for (label, nerd, ascii, expected) in [
        ("pill-unicode", false, false, " ◔ 21% "),
        ("pill-nerd", true, false, "\u{e0b6}\u{f0a9f} 21%\u{e0b4}"),
        ("pill-ascii", false, true, "[21%]"),
    ] {
        let mut input = sample_input();
        input.glyphs.nerd = nerd;
        input.glyphs.ascii = ascii;
        assert_context_region(label, &pill_cfg, &input, expected);
    }

    for (style, expected) in [
        (StatusLineStyle::Pill, " ◔ 21% "),
        (StatusLineStyle::Plain, "Ctx: 21%"),
        (StatusLineStyle::Powerline, " Ctx: 21% "),
    ] {
        let left_cfg = StatusLineConfig::default().with_style(style);
        assert_context_region(
            &format!("left-{style:?}"),
            &left_cfg,
            &sample_input(),
            expected,
        );

        let right_cfg = StatusLineConfig::with_segments(
            vec![StatusSegment::model()],
            vec![StatusSegment::context(), StatusSegment::expanded()],
        )
        .with_style(style);
        assert_context_region(
            &format!("right-{style:?}"),
            &right_cfg,
            &sample_input(),
            expected,
        );
    }

    let mut narrow = sample_input();
    narrow.width = 12;
    let narrow_out = render_statusline_output(&pill_cfg, &narrow, &BTreeMap::new());
    assert_eq!(
        narrow_out.regions,
        Vec::<SurfaceHitRegion>::new(),
        "dropped context segment must emit no hit region"
    );
}

#[test]
fn context_hit_region_aligns_after_preceding_right_segment() {
    for (style, expected_slice) in [
        (StatusLineStyle::Pill, " ◔ 21% "),
        (StatusLineStyle::Plain, "Ctx: 21%"),
        (StatusLineStyle::Powerline, " Ctx: 21% "),
    ] {
        let cfg = StatusLineConfig::with_segments(
            vec![StatusSegment::model()],
            vec![StatusSegment::expanded(), StatusSegment::context()],
        )
        .with_style(style);
        assert_context_region(&format!("{style:?}"), &cfg, &sample_input(), expected_slice);
    }
}

#[test]
fn context_hit_region_aligns_after_double_width_cjk_model_name() {
    let mut input = sample_input();
    input.model.display_name = Some("モデル名".to_owned());

    for (style, expected_col, expected_width, expected_slice) in [
        (StatusLineStyle::Pill, 11, 7, " ◔ 21% "),
        (StatusLineStyle::Plain, 12, 8, "Ctx: 21%"),
        (StatusLineStyle::Powerline, 11, 10, " Ctx: 21% "),
    ] {
        let cfg = StatusLineConfig::default().with_style(style);
        let out = render_statusline_output(&cfg, &input, &BTreeMap::new());
        assert_eq!(out.lines.len(), 1, "{style:?}");
        let plain = strip_ansi(&out.lines[0]);
        assert_eq!(out.regions.len(), 1, "{style:?}");
        let region = &out.regions[0];
        assert_eq!(region.row, 0, "{style:?}");
        assert_eq!(region.col, expected_col, "{style:?}: plain={plain:?}");
        assert_eq!(region.width, expected_width, "{style:?}: plain={plain:?}");
        assert_eq!(region.height, 1, "{style:?}");
        assert_eq!(
            slice_display_cols(&plain, region.col, region.width),
            expected_slice,
            "{style:?}: plain={plain:?} region={region:?}"
        );
    }
}

#[test]
fn raw_inputs_preserve_single_line_and_hit_region_alignment() {
    let mut input = sample_input();
    input.model.display_name = Some(concat!("\x1b[31m", "Test\tModel\n\x1b[0m").to_owned());
    input.status = concat!("tool:\x1b[33m", "run\tcmd\n\x1b[0m").to_owned();
    input.glyphs.status_separator = "\x1b[35m\t|\n\x1b[0m".to_owned();

    for (style, expected_col, expected_width, expected_slice) in [
        (StatusLineStyle::Plain, 22, 8, "Ctx: 21%"),
        (StatusLineStyle::Pill, 25, 7, " ◔ 21% "),
        (StatusLineStyle::Powerline, 23, 10, " Ctx: 21% "),
    ] {
        let cfg = StatusLineConfig::with_segments(
            vec![
                StatusSegment::model(),
                StatusSegment::status(),
                StatusSegment::context(),
            ],
            vec![StatusSegment::expanded()],
        )
        .with_style(style);
        let out = render_statusline_output(&cfg, &input, &BTreeMap::new());
        assert_eq!(out.lines.len(), 1, "{style:?}");
        let line = &out.lines[0];
        assert!(
            !line.contains('\n') && !line.contains('\r') && !line.contains('\t'),
            "{style:?}: raw control byte in {line:?}"
        );

        let plain = strip_ansi(line);
        assert_eq!(plain.width(), usize::from(input.width), "{style:?}");
        assert!(
            plain.contains("Test Model") && plain.contains("run cmd"),
            "{style:?}: plain={plain:?}"
        );
        if style == StatusLineStyle::Plain {
            assert!(
                plain.starts_with(" Test Model |run cmd |Ctx: 21%"),
                "plain={plain:?}"
            );
        }

        assert_eq!(out.regions.len(), 1, "{style:?}");
        let region = &out.regions[0];
        assert_eq!(region.row, 0, "{style:?}");
        assert_eq!(region.col, expected_col, "{style:?}: plain={plain:?}");
        assert_eq!(region.width, expected_width, "{style:?}: plain={plain:?}");
        assert_eq!(region.height, 1, "{style:?}");
        assert_eq!(
            slice_display_cols(&plain, region.col, region.width),
            expected_slice,
            "{style:?}: plain={plain:?} region={region:?}"
        );
    }
}

fn assert_context_region(
    label: &str,
    cfg: &StatusLineConfig,
    input: &StatusLineInput,
    expected_slice: &str,
) {
    let expected_action = HitRegionAction::SlashCommand {
        command: "/context".to_owned(),
    };
    let out = render_statusline_output(cfg, input, &BTreeMap::new());
    assert_eq!(out.lines.len(), 1, "{label}");
    let plain = strip_ansi(&out.lines[0]);
    assert_eq!(out.regions.len(), 1, "{label}");
    let region = &out.regions[0];
    assert_eq!(region.row, 0, "{label}");
    assert_eq!(region.height, 1, "{label}");
    assert_eq!(region.action, expected_action, "{label}");
    assert_eq!(
        slice_display_cols(&plain, region.col, region.width),
        expected_slice,
        "{label}: plain={plain:?} region={region:?}"
    );
}

fn slice_display_cols(text: &str, col: u16, width: u16) -> String {
    let start = usize::from(col);
    let end = start + usize::from(width);
    let mut out = String::new();
    let mut cursor = 0usize;
    for ch in text.chars() {
        let ch_w = ch.width().unwrap_or(0);
        if cursor >= start && cursor < end {
            out.push(ch);
        }
        cursor += ch_w;
    }
    out
}
