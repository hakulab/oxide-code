use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use insta::assert_snapshot;
use serde_json::{Value, json};
use tempfile::tempdir;
use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

use super::{
    RenderEnv, StatuslineEngine, format_mode_label, render_statusline_line,
    render_statusline_output,
};
use crate::color::{AnsiColor, Color, Effects, StyledSpan, parse_ansi_spans, rgb};
use crate::config::{
    CostConfig, CostDisplayMode, DirConfig, DirStyle, GitConfig, StatusLineConfig, StatusLineRow,
    StatusLineStyle, StatusSegment,
};
use crate::git::{GitCache, GitInfo};
use crate::protocol::{
    ContextInput, GlyphsInput, HitRegionAction, ModelInput, ResolvedTheme, SessionMode,
    StatusLineInput, SurfaceHitRegion, ThemeInput, ThemeStyle, TranscriptViewHintsInput,
    TranscriptViewMode, resolve_theme,
};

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
fn mode_segment_renders_all_modes_and_none_across_styles_and_glyphs() {
    let rows = collect_mode_matrix_rows();
    assert_snapshot!(
        rows.join("\n"),
        @"
    pill      unicode none  : | Test Model   ◔ 21% |
    pill      unicode auto  : | Test Model   Auto   ◔ 21% |
    pill      unicode plan  : | Test Model   Plan   ◔ 21% |
    pill      unicode manual: | Test Model   Manual   ◔ 21% |
    pill      unicode yolo  : | Test Model   ⚠ YOLO   ◔ 21% |
    pill      nerd    none  : |\u{e0b6}Test Model\u{e0b4} \u{e0b6}\u{f0a9f} 21%\u{e0b4}|
    pill      nerd    auto  : |\u{e0b6}Test Model\u{e0b4} \u{e0b6}Auto\u{e0b4} \u{e0b6}\u{f0a9f} 21%\u{e0b4}|
    pill      nerd    plan  : |\u{e0b6}Test Model\u{e0b4} \u{e0b6}Plan\u{e0b4} \u{e0b6}\u{f0a9f} 21%\u{e0b4}|
    pill      nerd    manual: |\u{e0b6}Test Model\u{e0b4} \u{e0b6}Manual\u{e0b4} \u{e0b6}\u{f0a9f} 21%\u{e0b4}|
    pill      nerd    yolo  : |\u{e0b6}Test Model\u{e0b4} \u{e0b6}⚠ YOLO\u{e0b4} \u{e0b6}\u{f0a9f} 21%\u{e0b4}|
    pill      ascii   none  : |[Test Model] [21%]|
    pill      ascii   auto  : |[Test Model] [Auto] [21%]|
    pill      ascii   plan  : |[Test Model] [Plan] [21%]|
    pill      ascii   manual: |[Test Model] [Manual] [21%]|
    pill      ascii   yolo  : |[Test Model] [! YOLO] [21%]|
    plain     unicode none  : |Test Model · ◔ 21%|
    plain     unicode auto  : |Test Model · Auto · ◔ 21%|
    plain     unicode plan  : |Test Model · Plan · ◔ 21%|
    plain     unicode manual: |Test Model · Manual · ◔ 21%|
    plain     unicode yolo  : |Test Model · ⚠ YOLO · ◔ 21%|
    plain     nerd    none  : |Test Model · \u{f0a9f} 21%|
    plain     nerd    auto  : |Test Model · Auto · \u{f0a9f} 21%|
    plain     nerd    plan  : |Test Model · Plan · \u{f0a9f} 21%|
    plain     nerd    manual: |Test Model · Manual · \u{f0a9f} 21%|
    plain     nerd    yolo  : |Test Model · ⚠ YOLO · \u{f0a9f} 21%|
    plain     ascii   none  : |Test Model · Ctx: 21%|
    plain     ascii   auto  : |Test Model · Auto · Ctx: 21%|
    plain     ascii   plan  : |Test Model · Plan · Ctx: 21%|
    plain     ascii   manual: |Test Model · Manual · Ctx: 21%|
    plain     ascii   yolo  : |Test Model · ! YOLO · Ctx: 21%|
    powerline unicode none  : | Test Model > ◔ 21% >                                   |
    powerline unicode auto  : | Test Model > Auto > ◔ 21% >                            |
    powerline unicode plan  : | Test Model > Plan > ◔ 21% >                            |
    powerline unicode manual: | Test Model > Manual > ◔ 21% >                          |
    powerline unicode yolo  : | Test Model > ⚠ YOLO > ◔ 21% >                          |
    powerline nerd    none  : | Test Model \u{e0b0} \u{f0a9f} 21% \u{e0b0}                                   |
    powerline nerd    auto  : | Test Model \u{e0b0} Auto \u{e0b0} \u{f0a9f} 21% \u{e0b0}                            |
    powerline nerd    plan  : | Test Model \u{e0b1} Plan \u{e0b0} \u{f0a9f} 21% \u{e0b0}                            |
    powerline nerd    manual: | Test Model \u{e0b0} Manual \u{e0b0} \u{f0a9f} 21% \u{e0b0}                          |
    powerline nerd    yolo  : | Test Model \u{e0b0} ⚠ YOLO \u{e0b0} \u{f0a9f} 21% \u{e0b0}                          |
    powerline ascii   none  : | Test Model > Ctx: 21% >                                |
    powerline ascii   auto  : | Test Model > Auto > Ctx: 21% >                         |
    powerline ascii   plan  : | Test Model > Plan > Ctx: 21% >                         |
    powerline ascii   manual: | Test Model > Manual > Ctx: 21% >                       |
    powerline ascii   yolo  : | Test Model > ! YOLO > Ctx: 21% >                       |
    "
    );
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

    let matrix = [42_u16, 41, 31, 24, 16, 8]
        .into_iter()
        .map(|width| {
            let mut framed = input.clone();
            framed.width = width;
            let plain = strip_ansi(&render_statusline_line(&cfg, &framed, &outputs));
            assert!(plain.width() <= usize::from(width));
            format!("{width:2}: |{plain}|")
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert_snapshot!(
        matrix,
        @"
    42: |Test Model · bash · ◔ 21% · main  EXPANDED|
    41: |Test Model · bash · ◔ 21% · main|
    31: |Test Model · bash · ◔ 21%|
    24: |Test Model · bash|
    16: |Test Model|
     8: |Test Mo…|
    "
    );
}

#[test]
fn narrow_width_preserves_mode_over_context_and_yolo_over_model() {
    let cfg = StatusLineConfig::with_segments(
        vec![
            StatusSegment::model(),
            StatusSegment::mode(),
            StatusSegment::context(),
        ],
        vec![StatusSegment::expanded()],
    )
    .with_style(StatusLineStyle::Plain);
    let outputs = BTreeMap::new();

    let mut plan_input = sample_input();
    plan_input.expanded = false;
    plan_input.session_mode = Some(SessionMode::Plan);

    let plan_matrix = [30_u16, 20, 14]
        .into_iter()
        .map(|width| {
            let mut framed = plan_input.clone();
            framed.width = width;
            let plain = strip_ansi(&render_statusline_line(&cfg, &framed, &outputs));
            assert!(plain.width() <= usize::from(width));
            format!("plan {width:2}: |{plain}|")
        })
        .collect::<Vec<_>>()
        .join("\n");

    let mut yolo_input = sample_input();
    yolo_input.expanded = false;
    yolo_input.session_mode = Some(SessionMode::Yolo);

    let yolo_matrix = [32_u16, 22, 14]
        .into_iter()
        .map(|width| {
            let mut framed = yolo_input.clone();
            framed.width = width;
            let plain = strip_ansi(&render_statusline_line(&cfg, &framed, &outputs));
            assert!(plain.width() <= usize::from(width));
            format!("yolo {width:2}: |{plain}|")
        })
        .collect::<Vec<_>>()
        .join("\n");

    // Explicit priority override disables the automatic YOLO boost.
    let explicit_cfg = StatusLineConfig::with_segments(
        vec![
            StatusSegment::model(),
            StatusSegment::mode().with_priority(70),
        ],
        vec![],
    )
    .with_style(StatusLineStyle::Plain);
    let mut explicit_yolo = yolo_input.clone();
    explicit_yolo.width = 14;
    let explicit_plain = strip_ansi(&render_statusline_line(
        &explicit_cfg,
        &explicit_yolo,
        &outputs,
    ));

    assert_snapshot!(
        format!("{plan_matrix}\n{yolo_matrix}\nexplicit 14: |{explicit_plain}|"),
        @"
    plan 30: |Test Model · Plan · ◔ 21%|
    plan 20: |Test Model · Plan|
    plan 14: |Test Model|
    yolo 32: |Test Model · ⚠ YOLO · ◔ 21%|
    yolo 22: |Test Model · ⚠ YOLO|
    yolo 14: |⚠ YOLO|
    explicit 14: |Test Model|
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

    let matrix = [31_u16, 30, 22, 15]
        .into_iter()
        .map(|width| {
            let mut framed = input.clone();
            framed.width = width;
            let plain = strip_ansi(&render_statusline_line(&cfg, &framed, &outputs));
            assert!(plain.width() <= usize::from(width));
            format!("{width:2}: |{plain}|")
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert_snapshot!(
        matrix,
        @"
    31: |ModelA · ◔ 21%  feat · EXPANDED|
    30: |ModelA         feat · EXPANDED|
    22: |ModelA        EXPANDED|
    15: |       EXPANDED|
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
    let matrix = [24_u16, 23, 16, 10]
        .into_iter()
        .map(|width| {
            let mut framed = input.clone();
            framed.width = width;
            let plain = strip_ansi(&render_statusline_line(&cfg, &framed, &outputs));
            assert!(plain.width() <= usize::from(width));
            format!("{width:2}: |{plain}|")
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert_snapshot!(
        matrix,
        @"
    24: |AAAA · BBBB  CCCC · DDDD|
    23: |AAAA · BBBB        CCCC|
    16: |AAAA · BBBB|
    10: |AAAA|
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
        let cfg = StatusLineConfig::with_segments(
            vec![
                StatusSegment::model(),
                StatusSegment::mode(),
                StatusSegment::context(),
            ],
            vec![StatusSegment::expanded()],
        )
        .with_style(style);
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
                if style == StatusLineStyle::Powerline && !plain.is_empty() {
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
        !busy.contains("bash") && busy.ends_with(" EXPANDED"),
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
        busy.ends_with("bash · EXPANDED"),
        "expected explicit right segments to render status before expanded: {busy:?}"
    );

    input.status = "idle".to_owned();
    let idle = strip_ansi(&render_statusline_line(&cfg, &input, &BTreeMap::new()));
    assert!(
        !idle.contains("bash") && idle.ends_with(" EXPANDED"),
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
        (StatusLineStyle::Plain, "◔ 21%"),
        (StatusLineStyle::Powerline, " ◔ 21% "),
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
    let narrow_out =
        render_statusline_output(&pill_cfg, &narrow, &BTreeMap::new(), RenderEnv::default());
    let regions = &narrow_out.regions;
    assert!(
        regions.iter().all(|r| {
            r.action
                != HitRegionAction::SlashCommand {
                    command: "/context".to_owned(),
                }
        }),
        "dropped context segment must emit no /context hit region: {regions:?}"
    );
}

#[test]
fn context_hit_region_aligns_after_preceding_right_segment() {
    for (style, expected_slice) in [
        (StatusLineStyle::Pill, " ◔ 21% "),
        (StatusLineStyle::Plain, "◔ 21%"),
        (StatusLineStyle::Powerline, " ◔ 21% "),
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
        (StatusLineStyle::Plain, 11, 5, "◔ 21%"),
        (StatusLineStyle::Powerline, 11, 7, " ◔ 21% "),
    ] {
        let cfg = StatusLineConfig::with_segments(
            vec![
                StatusSegment::model(),
                StatusSegment::mode(),
                StatusSegment::context(),
            ],
            vec![StatusSegment::expanded()],
        )
        .with_style(style);
        let (line, region) =
            assert_context_region(&format!("{style:?}"), &cfg, &input, expected_slice);
        let plain = strip_ansi(&line);
        assert_eq!(region.col, expected_col, "{style:?}: plain={plain:?}");
        assert_eq!(region.width, expected_width, "{style:?}: plain={plain:?}");
    }
}

#[test]
fn raw_inputs_preserve_single_line_and_hit_region_alignment() {
    let mut input = sample_input();
    input.model.display_name = Some(concat!("\x1b[31m", "Test\tModel\n\x1b[0m").to_owned());
    input.status = concat!("tool:\x1b[33m", "run\tcmd\n\x1b[0m").to_owned();
    input.glyphs.status_separator = "\x1b[35m\t|\n\x1b[0m".to_owned();

    for (style, expected_col, expected_width, expected_slice) in [
        (StatusLineStyle::Plain, 21, 5, "◔ 21%"),
        (StatusLineStyle::Pill, 25, 7, " ◔ 21% "),
        (StatusLineStyle::Powerline, 23, 7, " ◔ 21% "),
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
        let (line, region) =
            assert_context_region(&format!("{style:?}"), &cfg, &input, expected_slice);
        assert!(
            !line.contains('\n') && !line.contains('\r') && !line.contains('\t'),
            "{style:?}: raw control byte in {line:?}"
        );

        let plain = strip_ansi(&line);
        assert!(plain.width() <= usize::from(input.width), "{style:?}");
        assert!(
            plain.contains("Test Model") && plain.contains("run cmd"),
            "{style:?}: plain={plain:?}"
        );
        if style == StatusLineStyle::Plain {
            assert!(
                plain.starts_with("Test Model |run cmd |◔ 21%"),
                "plain={plain:?}"
            );
        }

        assert_eq!(region.col, expected_col, "{style:?}: plain={plain:?}");
        assert_eq!(region.width, expected_width, "{style:?}: plain={plain:?}");
    }
}

#[test]
fn default_single_row_layout_renders_dir_git_cost_across_styles_and_glyphs() {
    let git = GitInfo {
        branch: "main".to_owned(),
        ahead: 2,
        behind: 1,
        staged: 1,
        modified: 1,
        untracked: 0,
        conflicts: 0,
        is_worktree: false,
        worktree_name: None,
    };
    let mut entries = Vec::new();

    for (style_label, style) in [
        ("pill", StatusLineStyle::Pill),
        ("plain", StatusLineStyle::Plain),
        ("powerline", StatusLineStyle::Powerline),
    ] {
        let cfg = StatusLineConfig::default().with_style(style);
        for (glyph_label, nerd, ascii) in [
            ("unicode", false, false),
            ("nerd", true, false),
            ("ascii", false, true),
        ] {
            let mut input = sample_input();
            input.cwd = "/home/user/src/oxide-code".to_owned();
            input.cost_usd = Some(0.42);
            input.width = 92;
            input.glyphs.nerd = nerd;
            input.glyphs.ascii = ascii;

            let out = render_statusline_output(
                &cfg,
                &input,
                &BTreeMap::new(),
                RenderEnv {
                    git_info: Some(&git),
                    home: Some(Path::new("/home/user")),
                    ..RenderEnv::default()
                },
            );
            assert_eq!(out.lines.len(), 1, "{style_label}/{glyph_label}");
            assert_eq!(out.regions.len(), 5, "{style_label}/{glyph_label}");
            assert!(
                out.regions.iter().all(|region| region.row == 0),
                "{style_label}/{glyph_label}"
            );

            let row0 = strip_ansi(&out.lines[0]);
            if ascii || !nerd {
                assert_no_pua_chrome(&row0);
            }
            entries.push(format!("{style_label:9} {glyph_label:7}: |{row0}|"));
        }
    }

    assert_snapshot!(
        entries.join("\n"),
        @"
    pill      unicode: | oxide-code   main +1 !1 ↑2↓1   Test Model   ◔ 21%   $0.42                         EXPANDED |
    pill      nerd   : |\u{e0b6}\u{f024b} oxide-code\u{e0b4} \u{e0b6}\u{e0a0} main +1 !1 ↑2↓1\u{e0b4} \u{e0b6}Test Model\u{e0b4} \u{e0b6}\u{f0a9f} 21%\u{e0b4} \u{e0b6}$0.42\u{e0b4}                   \u{e0b6}EXPANDED\u{e0b4}|
    pill      ascii  : |[oxide-code] [main +1 !1 >2<1] [Test Model] [21%] [$0.42]                         [EXPANDED]|
    plain     unicode: |oxide-code · main +1 !1 ↑2↓1 · Test Model · ◔ 21% · $0.42                           EXPANDED|
    plain     nerd   : |\u{f024b} oxide-code · \u{e0a0} main +1 !1 ↑2↓1 · Test Model · \u{f0a9f} 21% · $0.42                       EXPANDED|
    plain     ascii  : |oxide-code · main +1 !1 >2<1 · Test Model · Ctx: 21% · $0.42                        EXPANDED|
    powerline unicode: | oxide-code > main +1 !1 ↑2↓1 > Test Model > ◔ 21% > $0.42 >                     < EXPANDED |
    powerline nerd   : | \u{f024b} oxide-code \u{e0b1} \u{e0a0} main +1 !1 ↑2↓1 \u{e0b0} Test Model \u{e0b0} \u{f0a9f} 21% \u{e0b0} $0.42 \u{e0b0}                 \u{e0b2} EXPANDED |
    powerline ascii  : | oxide-code > main +1 !1 >2<1 > Test Model > Ctx: 21% > $0.42 >                  < EXPANDED |
    "
    );
}

#[test]
fn git_segment_applies_semantic_colors_across_styles() {
    let theme = resolve_theme(&ThemeInput::default());
    assert_ne!(
        theme.success.fg, theme.tool_ok.fg,
        "clean git green must stay distinct from Catppuccin blue context_low"
    );
    let info = GitInfo {
        branch: "main".to_owned(),
        conflicts: 1,
        staged: 2,
        modified: 3,
        untracked: 4,
        ahead: 1,
        ..GitInfo::default()
    };

    let input = sample_input();
    for (style_label, style, expected_bg) in [
        ("pill", StatusLineStyle::Pill, theme.border.fg),
        ("plain", StatusLineStyle::Plain, None),
        ("powerline", StatusLineStyle::Powerline, theme.border.fg),
    ] {
        let cfg =
            StatusLineConfig::with_segments(vec![StatusSegment::git()], vec![]).with_style(style);
        let out = render_statusline_output(
            &cfg,
            &input,
            &BTreeMap::new(),
            RenderEnv {
                git_info: Some(&info),
                ..RenderEnv::default()
            },
        );
        let spans = parse_ansi_spans(&out.lines[0]);
        let branch = spans
            .iter()
            .find(|s| s.text == "main")
            .expect("git branch span");
        let conflicts = spans
            .iter()
            .find(|s| s.text == "=1")
            .expect("conflict marker span");
        let changes = spans
            .iter()
            .find(|s| s.text == "+2 !3 ?4")
            .expect("changes marker span");
        let ab = spans
            .iter()
            .find(|s| s.text.contains("↑1"))
            .expect("ahead marker span");

        assert_eq!(branch.style.fg, theme.success.fg, "{style_label} branch fg");
        assert_eq!(branch.style.bg, expected_bg, "{style_label} branch bg");
        assert_eq!(
            conflicts.style.fg, theme.tool_error.fg,
            "{style_label} conflicts fg"
        );
        assert_eq!(
            conflicts.style.bg, expected_bg,
            "{style_label} conflicts bg"
        );
        assert_eq!(
            changes.style.fg, theme.tool_running.fg,
            "{style_label} changes fg"
        );
        assert_eq!(changes.style.bg, expected_bg, "{style_label} changes bg");
        assert_eq!(ab.style.fg, theme.border_focused.fg, "{style_label} ab fg");
        assert_eq!(ab.style.bg, expected_bg, "{style_label} ab bg");
    }
}

#[test]
fn transcript_view_badge_renders_focus_expanded_and_hidden_with_legacy_fallback() {
    let theme = resolve_theme(&ThemeInput::default());
    for style in [
        StatusLineStyle::Pill,
        StatusLineStyle::Plain,
        StatusLineStyle::Powerline,
    ] {
        let cfg = StatusLineConfig::with_segments(vec![], vec![StatusSegment::expanded()])
            .with_style(style);

        let mut normal = sample_input();
        normal.expanded = true;
        normal.transcript_view = Some(TranscriptViewMode::Normal);
        assert!(
            render_statusline_output(&cfg, &normal, &BTreeMap::new(), RenderEnv::default())
                .lines
                .is_empty(),
            "{style:?} explicit Normal transcript_view overrides legacy expanded=true"
        );

        let mut legacy_expanded = sample_input();
        legacy_expanded.expanded = true;
        legacy_expanded.transcript_view = None;
        let legacy_out = render_statusline_output(
            &cfg,
            &legacy_expanded,
            &BTreeMap::new(),
            RenderEnv::default(),
        );
        assert!(
            strip_ansi(&legacy_out.lines[0]).contains("EXPANDED"),
            "{style:?} legacy expanded=true renders EXPANDED"
        );

        let mut focus = sample_input();
        focus.expanded = false;
        focus.transcript_view = Some(TranscriptViewMode::Focus);
        let focus_out =
            render_statusline_output(&cfg, &focus, &BTreeMap::new(), RenderEnv::default());
        let focus_spans = parse_ansi_spans(&focus_out.lines[0]);
        let focus_span = focus_spans
            .iter()
            .find(|s| s.text == "FOCUS")
            .expect("FOCUS span");
        match style {
            StatusLineStyle::Plain => {
                assert_eq!(focus_span.style.fg, theme.border_focused.fg);
            }
            StatusLineStyle::Pill | StatusLineStyle::Powerline => {
                assert_eq!(focus_span.style.bg, theme.border_focused.fg);
            }
        }
    }
}

#[test]
fn cost_segment_emits_stats_hit_region_aligned_across_styles() {
    let mut input = sample_input();
    input.cost_usd = Some(0.42);
    for (style, expected_slice) in [
        (StatusLineStyle::Pill, " $0.42 "),
        (StatusLineStyle::Plain, "$0.42"),
        (StatusLineStyle::Powerline, " $0.42 "),
    ] {
        let cfg = StatusLineConfig::with_segments(
            vec![StatusSegment::model(), StatusSegment::cost()],
            vec![],
        )
        .with_style(style);
        let out = render_statusline_output(&cfg, &input, &BTreeMap::new(), RenderEnv::default());
        let region = out
            .regions
            .iter()
            .find(|r| {
                r.action
                    == HitRegionAction::SlashCommand {
                        command: "/stats".to_owned(),
                    }
            })
            .expect("stats hit region");
        let plain = strip_ansi(&out.lines[0]);
        assert_eq!(
            slice_display_cols(&plain, region.col, region.width),
            expected_slice,
            "{style:?} plain={plain:?} region={region:?}"
        );
    }
}

#[test]
fn multi_row_collapses_empty_rows_and_stamps_hit_region_rows() {
    let cfg = StatusLineConfig::with_rows(vec![
        StatusLineRow::new(vec![StatusSegment::dir()], vec![]),
        StatusLineRow::new(vec![StatusSegment::status()], vec![]),
        StatusLineRow::new(
            vec![StatusSegment::model(), StatusSegment::context()],
            vec![],
        ),
    ]);

    // Row 0 is visible, row 1 (idle status) collapses, so row 2 emits at index 1.
    let mut with_cwd = sample_input();
    with_cwd.cwd = "/home/user/app".to_owned();
    let out_two = render_statusline_output(&cfg, &with_cwd, &BTreeMap::new(), RenderEnv::default());
    assert_eq!(out_two.lines.len(), 2);
    assert_eq!(out_two.regions.len(), 3);
    assert_eq!(out_two.regions[0].row, 0);
    assert_eq!(out_two.regions[1].row, 1);
    assert_eq!(out_two.regions[2].row, 1);

    // Row 0 (empty cwd) and row 1 (idle status) both collapse, so row 2 emits at index 0.
    let mut no_cwd = sample_input();
    no_cwd.cwd = String::new();
    let out_one = render_statusline_output(&cfg, &no_cwd, &BTreeMap::new(), RenderEnv::default());
    assert_eq!(out_one.lines.len(), 1);
    assert_eq!(out_one.regions.len(), 2);
    assert_eq!(out_one.regions[0].row, 0);
    assert_eq!(out_one.regions[1].row, 0);
}

#[test]
fn cost_segment_visibility_and_formatting() {
    let cost_cfg = StatusLineConfig::with_segments(vec![StatusSegment::cost()], vec![])
        .with_style(StatusLineStyle::Plain);
    for (cost, expected) in [
        (None, None),
        (Some(0.0), None),
        (Some(0.004), None),
        (Some(-1.0), None),
        (Some(f64::NAN), None),
        (Some(0.005), Some("$0.01")),
        (Some(0.42), Some("$0.42")),
        (Some(12.345), Some("$12.35")),
    ] {
        let mut input = sample_input();
        input.cost_usd = cost;
        let out =
            render_statusline_output(&cost_cfg, &input, &BTreeMap::new(), RenderEnv::default());
        match expected {
            Some(needle) => {
                assert_eq!(out.lines.len(), 1, "cost={cost:?}");
                assert!(
                    strip_ansi(&out.lines[0]).contains(needle),
                    "cost={cost:?} expected {needle} in {:?}",
                    strip_ansi(&out.lines[0])
                );
            }
            None => assert!(out.lines.is_empty(), "cost={cost:?} should omit row"),
        }
    }
}

#[test]
fn git_and_dir_options_control_visibility_and_formatting() {
    let mut cfg =
        StatusLineConfig::with_segments(vec![StatusSegment::dir(), StatusSegment::git()], vec![])
            .with_style(StatusLineStyle::Plain);
    cfg.dir = DirConfig {
        style: DirStyle::RelativeToGit,
        max_depth: None,
    };
    cfg.git = GitConfig {
        show_status: false,
        show_counts: true,
        show_ahead_behind: false,
        show_untracked: false,
        show_worktree: true,
        max_branch_len: Some(10),
    };
    let git = GitInfo {
        branch: "feature/very-long-branch-name".to_owned(),
        ahead: 3,
        behind: 2,
        staged: 1,
        modified: 2,
        untracked: 4,
        conflicts: 0,
        is_worktree: true,
        worktree_name: None,
    };
    let mut input = sample_input();
    input.cwd = "/home/user/repo/crates/ox-tui".to_owned();
    input.width = 70;

    let env = RenderEnv {
        git_info: Some(&git),
        home: Some(Path::new("/home/user")),
        git_root: Some(Path::new("/home/user/repo")),
        main_repo_root: None,
    };
    let out = render_statusline_output(&cfg, &input, &BTreeMap::new(), env);
    let plain = strip_ansi(&out.lines[0]);
    assert!(plain.contains("repo/crates/ox-tui"), "plain={plain:?}");
    assert!(plain.contains("wt:feature/v…"), "plain={plain:?}");
    assert!(
        !plain.contains('+') && !plain.contains('!') && !plain.contains('?'),
        "show_status=false: {plain:?}"
    );
    assert!(!plain.contains("↑3"), "show_ahead_behind=false: {plain:?}");

    cfg.git = GitConfig {
        show_status: true,
        show_counts: false,
        show_ahead_behind: false,
        show_untracked: true,
        show_worktree: false,
        max_branch_len: None,
    };
    let with_untracked =
        strip_ansi(&render_statusline_output(&cfg, &input, &BTreeMap::new(), env).lines[0]);
    assert!(
        with_untracked.contains("+!?"),
        "show_untracked=true: {with_untracked:?}"
    );
    assert!(
        !with_untracked.contains("wt:"),
        "show_worktree=false: {with_untracked:?}"
    );

    cfg.git.show_untracked = false;
    let without_untracked =
        strip_ansi(&render_statusline_output(&cfg, &input, &BTreeMap::new(), env).lines[0]);
    assert!(
        without_untracked.contains("+!") && !without_untracked.contains('?'),
        "show_untracked=false: {without_untracked:?}"
    );
}

#[test]
fn per_row_style_override_renders_mixed_styles_across_rows() {
    let cfg = StatusLineConfig::with_rows(vec![
        StatusLineRow::new(vec![StatusSegment::dir(), StatusSegment::git()], vec![])
            .with_style(StatusLineStyle::Plain),
        StatusLineRow::new(
            vec![StatusSegment::model(), StatusSegment::context()],
            vec![StatusSegment::expanded()],
        ),
    ])
    .with_style(StatusLineStyle::Pill);

    let git = GitInfo {
        branch: "main".to_owned(),
        ..GitInfo::default()
    };
    let mut input = sample_input();
    input.cwd = "/home/user/src/oxide-code".to_owned();
    input.width = 60;

    let out = render_statusline_output(
        &cfg,
        &input,
        &BTreeMap::new(),
        RenderEnv {
            git_info: Some(&git),
            home: Some(Path::new("/home/user")),
            ..RenderEnv::default()
        },
    );
    assert_eq!(out.lines.len(), 2);

    // Row 0 uses the per-row `plain` override on a transparent background.
    let row0_spans = parse_ansi_spans(&out.lines[0]);
    assert!(
        row0_spans.iter().all(|s| s.style.bg.is_none()),
        "plain row should stay transparent: {row0_spans:?}"
    );
    let row0_plain = strip_ansi(&out.lines[0]);
    assert!(
        row0_plain.contains("oxide-code · main"),
        "row0={row0_plain:?}"
    );

    // Row 1 inherits the top-level `pill` style.
    let row1_spans = parse_ansi_spans(&out.lines[1]);
    assert!(
        row1_spans
            .iter()
            .any(|s| s.text == "Test Model" && s.style.bg.is_some()),
        "pill row should carry pill background: {row1_spans:?}"
    );
    assert_eq!(out.regions.len(), 4);
    assert_eq!(out.regions[0].row, 0);
    assert_eq!(out.regions[1].row, 0);
    assert_eq!(out.regions[2].row, 1);
    assert_eq!(out.regions[3].row, 1);
}

#[test]
fn git_worktree_deduplicates_matching_names_and_formats_differing_names() {
    let cfg = StatusLineConfig::with_segments(vec![StatusSegment::git()], vec![])
        .with_style(StatusLineStyle::Plain);
    let cases = [
        (
            "matching branch",
            "alpha3",
            Some("alpha3"),
            false,
            false,
            "wt:alpha3",
        ),
        (
            "matching branch tail",
            "feat/alpha3",
            Some("alpha3"),
            false,
            false,
            "wt:feat/alpha3",
        ),
        (
            "differing unicode",
            "main",
            Some("alpha3"),
            false,
            false,
            "wt:alpha3 · main",
        ),
        (
            "differing nerd",
            "main",
            Some("alpha3"),
            true,
            false,
            "\u{f062c} alpha3 · main",
        ),
        (
            "differing ascii",
            "main",
            Some("alpha3"),
            false,
            true,
            "wt:alpha3 | main",
        ),
    ];

    for (label, branch, wt_name, nerd, ascii, expected) in cases {
        let info = GitInfo {
            branch: branch.to_owned(),
            is_worktree: true,
            worktree_name: wt_name.map(str::to_owned),
            ..GitInfo::default()
        };
        let mut input = sample_input();
        input.glyphs.nerd = nerd;
        input.glyphs.ascii = ascii;
        let out = render_statusline_output(
            &cfg,
            &input,
            &BTreeMap::new(),
            RenderEnv {
                git_info: Some(&info),
                ..RenderEnv::default()
            },
        );
        let plain = strip_ansi(&out.lines[0]);
        assert_eq!(plain, expected, "case `{label}`");
        if !nerd || ascii {
            assert_no_pua_chrome(&plain);
        }
    }
}

#[test]
fn default_pill_layout_emits_all_six_allowlisted_hit_regions() {
    let git = GitInfo {
        branch: "main".to_owned(),
        ..GitInfo::default()
    };
    let mut input = sample_input();
    input.cwd = "/home/user/src/oxide-code".to_owned();
    input.reasoning_effort = Some("high".to_owned());
    input.cost_usd = Some(0.42);
    input.width = 100;

    let cfg = StatusLineConfig::default();
    let out = render_statusline_output(
        &cfg,
        &input,
        &BTreeMap::new(),
        RenderEnv {
            git_info: Some(&git),
            home: Some(Path::new("/home/user")),
            ..RenderEnv::default()
        },
    );
    let plain = strip_ansi(&out.lines[0]);
    let actual: Vec<(&str, String)> = out
        .regions
        .iter()
        .map(|region| {
            let HitRegionAction::SlashCommand { command } = &region.action else {
                panic!("expected slash_command hit region, got {:?}", region.action);
            };
            (
                command.as_str(),
                slice_display_cols(&plain, region.col, region.width),
            )
        })
        .collect();
    assert_eq!(
        actual,
        vec![
            ("/resume", " oxide-code ".to_owned()),
            ("/diff", " main ".to_owned()),
            ("/model", " Test Model ".to_owned()),
            ("/effort", " high ".to_owned()),
            ("/context", " ◔ 21% ".to_owned()),
            ("/stats", " $0.42 ".to_owned()),
        ]
    );
}

#[tokio::test]
async fn statusline_engine_renders_single_row_for_git_repo_subdirectory() {
    let dir = tempdir().expect("tempdir");
    let repo = dir.path().join("demo-repo");
    let subdir = repo.join("crates/ox-tui");
    std::fs::create_dir_all(&subdir).expect("create repo subdir");

    crate::test_support::run_git(&repo, &["init", "-b", "main"]);
    crate::test_support::run_git(&repo, &["config", "user.email", "test@example.com"]);
    crate::test_support::run_git(&repo, &["config", "user.name", "Test User"]);
    std::fs::write(repo.join("README.md"), "hello\n").expect("write README");
    crate::test_support::run_git(&repo, &["add", "README.md"]);
    crate::test_support::run_git(&repo, &["commit", "-m", "initial"]);

    let engine = StatuslineEngine::with_git_cache(
        GitCache::with_durations(
            Duration::from_secs(2),
            Duration::from_secs(30),
            Duration::from_secs(5),
        ),
        Duration::from_secs(5),
    );
    let mut input = sample_input();
    input.cwd = subdir.to_string_lossy().into_owned();
    input.width = 90;
    input.config = json!({
        "style": "plain",
        "dir": { "style": "relative_to_git" },
    });

    let out = engine.render(&input).await.expect("engine render succeeds");
    assert_eq!(out.lines.len(), 1);
    assert_eq!(out.regions.len(), 4);
    assert!(out.regions.iter().all(|r| r.row == 0));

    let row0 = strip_ansi(&out.lines[0]);
    assert!(row0.contains("demo-repo/crates/ox-tui"), "row0={row0:?}");
    assert!(row0.contains("main"), "row0={row0:?}");
    assert!(row0.contains("Test Model"), "row0={row0:?}");
}

#[tokio::test]
async fn statusline_engine_displays_main_repo_name_and_worktree_branch_in_linked_worktree() {
    let dir = tempdir().expect("tempdir");
    let repo = dir.path().join("demo-repo");
    let wt_dir = dir.path().join("wt-alpha");
    std::fs::create_dir_all(&repo).expect("create repo dir");

    crate::test_support::run_git(&repo, &["init", "-b", "main"]);
    crate::test_support::run_git(&repo, &["config", "user.email", "test@example.com"]);
    crate::test_support::run_git(&repo, &["config", "user.name", "Test User"]);
    std::fs::write(repo.join("README.md"), "hello\n").expect("write README");
    crate::test_support::run_git(&repo, &["add", "README.md"]);
    crate::test_support::run_git(&repo, &["commit", "-m", "initial"]);
    let wt_str = wt_dir.to_string_lossy().into_owned();
    crate::test_support::run_git(&repo, &["worktree", "add", "-b", "feat/work", &wt_str]);

    let engine = StatuslineEngine::with_git_cache(
        GitCache::with_durations(
            Duration::from_secs(2),
            Duration::from_secs(30),
            Duration::from_secs(5),
        ),
        Duration::from_secs(5),
    );
    let mut input = sample_input();
    input.cwd = wt_str;
    input.width = 90;
    input.config = json!({ "style": "plain" });

    let out = engine.render(&input).await.expect("engine render succeeds");
    assert_eq!(out.lines.len(), 1);
    let row0 = strip_ansi(&out.lines[0]);
    assert!(row0.contains("demo-repo"), "row0={row0:?}");
    assert!(row0.contains("wt:wt-alpha · feat/work"), "row0={row0:?}");
}

#[test]
fn normal_view_renders_plain_muted_shortcut_hint_across_styles_and_drops_first_when_narrow() {
    let mut input = sample_input();
    input.expanded = false;
    input.transcript_view = Some(TranscriptViewMode::Normal);
    input.view_hints = Some(TranscriptViewHintsInput {
        expand: Some("Ctrl+O".to_owned()),
        focus: Some("Alt+O".to_owned()),
    });
    input.width = 90;

    let empty = BTreeMap::new();
    let env = RenderEnv::default();

    for (style, ascii) in [
        (StatusLineStyle::Pill, false),
        (StatusLineStyle::Pill, true),
        (StatusLineStyle::Plain, false),
        (StatusLineStyle::Plain, true),
        (StatusLineStyle::Powerline, false),
        (StatusLineStyle::Powerline, true),
    ] {
        let mut case_input = input.clone();
        case_input.glyphs.ascii = ascii;
        let cfg = StatusLineConfig::default().with_style(style);
        let out = render_statusline_output(&cfg, &case_input, &empty, env);
        let plain = strip_ansi(&out.lines[0]);
        let expected_hint = if ascii {
            "Ctrl+O expand | Alt+O focus"
        } else {
            "Ctrl+O expand · Alt+O focus"
        };
        assert!(
            plain.contains(expected_hint),
            "style={style:?} ascii={ascii}: expected `{expected_hint}` in {plain:?}"
        );
        assert!(
            !plain.contains(&format!("[{expected_hint}]")),
            "style={style:?} ascii={ascii}: normal hint must not use ASCII brackets: {plain:?}"
        );
        assert!(
            !plain.contains(&format!("< {expected_hint}")),
            "style={style:?} ascii={ascii}: normal hint must not use powerline chevron: {plain:?}"
        );
        assert!(
            out.regions.iter().all(|r| !matches!(
                &r.action,
                HitRegionAction::SlashCommand { command } if command.contains("expand")
            )),
            "expanded slot must not emit a hit region"
        );
    }

    // Narrow width drops the priority-10 hint atomically before higher-priority segments.
    let mut narrow = input.clone();
    narrow.width = 40;
    let narrow_out = render_statusline_output(&StatusLineConfig::default(), &narrow, &empty, env);
    let narrow_plain = strip_ansi(&narrow_out.lines[0]);
    assert!(narrow_plain.contains("Test Model"));
    assert!(narrow_plain.contains("21%"));
    assert!(!narrow_plain.contains("Ctrl+O"));
    assert!(!narrow_plain.contains("Alt+O"));

    // show_hint = false suppresses Normal-view hints while keeping EXPANDED and FOCUS badges.
    let mut no_hint_cfg = StatusLineConfig::default();
    no_hint_cfg.expanded.show_hint = false;
    let suppressed = render_statusline_line(&no_hint_cfg, &input, &empty);
    assert!(!strip_ansi(&suppressed).contains("Ctrl+O"));

    let mut focus_input = input.clone();
    focus_input.transcript_view = Some(TranscriptViewMode::Focus);
    let focus_line = render_statusline_line(&no_hint_cfg, &focus_input, &empty);
    assert!(strip_ansi(&focus_line).contains("FOCUS"));

    // ANSI and control sequences in view_hints are sanitized.
    let default_cfg = StatusLineConfig::default();
    let mut dirty = input.clone();
    dirty.view_hints = Some(TranscriptViewHintsInput {
        expand: Some("\x1b[31mCtrl+O\x1b[0m".to_owned()),
        focus: Some("Alt+O\x07".to_owned()),
    });
    let clean = strip_ansi(&render_statusline_line(&default_cfg, &dirty, &empty));
    assert!(clean.contains("Ctrl+O expand · Alt+O focus"));
    assert!(!clean.contains('\x07'));

    // Single-hint bound renders without a dangling separator, and whitespace-only hints omit.
    let mut single_hint = input.clone();
    single_hint.view_hints = Some(TranscriptViewHintsInput {
        expand: Some("Ctrl+O".to_owned()),
        focus: None,
    });
    let single_plain = strip_ansi(&render_statusline_line(&default_cfg, &single_hint, &empty));
    assert!(single_plain.contains("Ctrl+O expand"));
    assert!(!single_plain.contains("·"));
    assert!(!single_plain.contains("focus"));

    let mut blank_hints = input;
    blank_hints.view_hints = Some(TranscriptViewHintsInput {
        expand: Some("   ".to_owned()),
        focus: Some("\t\x1b[31m\x1b[0m".to_owned()),
    });
    let blank_plain = strip_ansi(&render_statusline_line(
        &StatusLineConfig::default(),
        &blank_hints,
        &BTreeMap::new(),
    ));
    assert!(!blank_plain.contains("expand"));
    assert!(!blank_plain.contains("focus"));
}

#[test]
fn cost_session_and_today_modes_across_styles() {
    for style in [
        StatusLineStyle::Pill,
        StatusLineStyle::Plain,
        StatusLineStyle::Powerline,
    ] {
        let mut session_cfg =
            StatusLineConfig::with_segments(vec![StatusSegment::cost()], vec![]).with_style(style);
        session_cfg.cost = CostConfig {
            mode: CostDisplayMode::Session,
        };
        let mut input = sample_input();
        input.cost_usd = Some(1.23);
        input.today_cost_usd = Some(9.87);
        let out =
            render_statusline_output(&session_cfg, &input, &BTreeMap::new(), RenderEnv::default());
        let plain = strip_ansi(&out.lines[0]);
        assert!(plain.contains("$1.23"), "{style:?}: {plain}");
        assert!(!plain.contains("Today"), "{style:?}: {plain}");
        assert_eq!(out.regions.len(), 1);
        assert_eq!(
            out.regions[0].action,
            HitRegionAction::SlashCommand {
                command: "/stats".to_owned(),
            }
        );

        let mut today_cfg = session_cfg;
        today_cfg.cost.mode = CostDisplayMode::Today;
        for (today_val, expected) in [
            (Some(0.0), Some("Today: $0.00")),
            (Some(0.001), Some("Today: $0.00")),
            (Some(4.5), Some("Today: $4.50")),
            (None, None),
            (Some(-0.5), None),
            (Some(f64::NAN), None),
        ] {
            let mut input = sample_input();
            input.cost_usd = Some(1.23);
            input.today_cost_usd = today_val;
            let out = render_statusline_output(
                &today_cfg,
                &input,
                &BTreeMap::new(),
                RenderEnv::default(),
            );
            match expected {
                Some(want) => {
                    let plain = strip_ansi(&out.lines[0]);
                    assert!(plain.contains(want), "{style:?} {today_val:?}: {plain}");
                    assert_eq!(
                        out.regions[0].action,
                        HitRegionAction::SlashCommand {
                            command: "/stats".to_owned(),
                        }
                    );
                }
                None => assert_eq!(
                    out.lines,
                    Vec::<String>::new(),
                    "{style:?} {today_val:?}: {out:?}"
                ),
            }
        }
    }
}

#[test]
fn cost_session_and_today_combined_mode_and_fallbacks_across_styles() {
    for style in [
        StatusLineStyle::Pill,
        StatusLineStyle::Plain,
        StatusLineStyle::Powerline,
    ] {
        let mut both_cfg =
            StatusLineConfig::with_segments(vec![StatusSegment::cost()], vec![]).with_style(style);
        both_cfg.cost = CostConfig {
            mode: CostDisplayMode::SessionAndToday,
        };

        let mut unicode_input = sample_input();
        unicode_input.cost_usd = Some(1.23);
        unicode_input.today_cost_usd = Some(12.34);
        let unicode_out = render_statusline_output(
            &both_cfg,
            &unicode_input,
            &BTreeMap::new(),
            RenderEnv::default(),
        );
        assert!(
            strip_ansi(&unicode_out.lines[0]).contains("$1.23 · Today: $12.34"),
            "{style:?}: {}",
            strip_ansi(&unicode_out.lines[0])
        );
        assert_eq!(unicode_out.regions.len(), 1);
        assert_eq!(
            unicode_out.regions[0].action,
            HitRegionAction::SlashCommand {
                command: "/stats".to_owned(),
            }
        );

        let mut ascii_input = unicode_input;
        ascii_input.glyphs.ascii = true;
        let ascii_out = render_statusline_output(
            &both_cfg,
            &ascii_input,
            &BTreeMap::new(),
            RenderEnv::default(),
        );
        assert!(
            strip_ansi(&ascii_out.lines[0]).contains("$1.23 | Today: $12.34"),
            "{style:?}: {}",
            strip_ansi(&ascii_out.lines[0])
        );

        let mut session_only = sample_input();
        session_only.cost_usd = Some(1.23);
        session_only.today_cost_usd = None;
        let session_only_out = render_statusline_output(
            &both_cfg,
            &session_only,
            &BTreeMap::new(),
            RenderEnv::default(),
        );
        let session_only_plain = strip_ansi(&session_only_out.lines[0]);
        assert!(session_only_plain.contains("$1.23"));
        assert!(!session_only_plain.contains("Today"));

        let mut today_only = sample_input();
        today_only.cost_usd = Some(0.001);
        today_only.today_cost_usd = Some(3.45);
        let today_only_out = render_statusline_output(
            &both_cfg,
            &today_only,
            &BTreeMap::new(),
            RenderEnv::default(),
        );
        let today_only_plain = strip_ansi(&today_only_out.lines[0]);
        assert!(today_only_plain.contains("Today: $3.45"));
        assert!(!today_only_plain.contains("·"));

        let mut neither = sample_input();
        neither.cost_usd = None;
        neither.today_cost_usd = None;
        assert_eq!(
            render_statusline_output(&both_cfg, &neither, &BTreeMap::new(), RenderEnv::default())
                .lines,
            Vec::<String>::new()
        );
    }
}

#[test]
fn session_and_today_cost_degrades_to_compact_session_label_before_ellipsis() {
    for style in [
        StatusLineStyle::Pill,
        StatusLineStyle::Plain,
        StatusLineStyle::Powerline,
    ] {
        let mut cfg =
            StatusLineConfig::with_segments(vec![StatusSegment::cost()], vec![]).with_style(style);
        cfg.cost = CostConfig {
            mode: CostDisplayMode::SessionAndToday,
        };

        // Width 12 cannot fit "$1.23 · Today: $12.34" (21 cols) but fits compact "$1.23"
        // (5 cols + overhead ≤ 3).
        let mut narrow = sample_input();
        narrow.cost_usd = Some(1.23);
        narrow.today_cost_usd = Some(12.34);
        narrow.width = 12;

        let out = render_statusline_output(&cfg, &narrow, &BTreeMap::new(), RenderEnv::default());
        let plain = strip_ansi(&out.lines[0]);
        assert!(
            plain.contains("$1.23"),
            "{style:?} should degrade to compact session label: {plain:?}"
        );
        assert!(
            !plain.contains("Today") && !plain.contains('…'),
            "{style:?} should drop Today cleanly without ellipsis: {plain:?}"
        );

        // Even narrower width (4 cols) falls back to ellipsis truncation on the compact label.
        narrow.width = 4;
        let very_narrow =
            render_statusline_output(&cfg, &narrow, &BTreeMap::new(), RenderEnv::default());
        let very_narrow_plain = strip_ansi(&very_narrow.lines[0]);
        assert!(
            very_narrow_plain.contains('…'),
            "{style:?} should ellipsis-truncate when compact label also overflows: {very_narrow_plain:?}"
        );
    }
}

#[test]
fn context_without_window_formats_raw_tokens_across_styles_and_glyphs() {
    let cases = [
        (StatusLineStyle::Pill, None, 0, false, false, " ○ 0k "),
        (
            StatusLineStyle::Pill,
            Some(0),
            12_000,
            false,
            false,
            " ◑ 12k ",
        ),
        (
            StatusLineStyle::Pill,
            None,
            1_500,
            true,
            false,
            "\u{e0b6}\u{f0aa1} 1.5k\u{e0b4}",
        ),
        (StatusLineStyle::Pill, None, 12_500, false, true, "[12k]"),
        (StatusLineStyle::Plain, None, 0, false, false, "○ 0k"),
        (
            StatusLineStyle::Plain,
            Some(0),
            12_000,
            false,
            false,
            "◑ 12k",
        ),
        (StatusLineStyle::Plain, None, 0, true, false, "\u{f0130} 0k"),
        (
            StatusLineStyle::Plain,
            None,
            1_500,
            true,
            false,
            "\u{f0aa1} 1.5k",
        ),
        (
            StatusLineStyle::Plain,
            None,
            12_500,
            false,
            true,
            "Ctx: 12k",
        ),
        (StatusLineStyle::Powerline, None, 0, false, false, " ○ 0k >"),
        (
            StatusLineStyle::Powerline,
            Some(0),
            12_000,
            false,
            false,
            " ◑ 12k >",
        ),
        (
            StatusLineStyle::Powerline,
            None,
            1_500,
            true,
            false,
            " \u{f0aa1} 1.5k \u{e0b0}",
        ),
        (
            StatusLineStyle::Powerline,
            None,
            12_500,
            false,
            true,
            " Ctx: 12k >",
        ),
    ];

    for (style, window_size, used_tokens, nerd, ascii, expected) in cases {
        let cfg = StatusLineConfig::with_segments(vec![StatusSegment::context()], vec![])
            .with_style(style);
        let mut input = sample_input();
        input.context.window_size = window_size;
        input.context.used_tokens = used_tokens;
        input.glyphs.nerd = nerd;
        input.glyphs.ascii = ascii;
        input.width = 24;

        let plain = strip_ansi(&render_statusline_line(&cfg, &input, &BTreeMap::new()));
        if style == StatusLineStyle::Powerline {
            assert!(
                plain.starts_with(expected),
                "style={style:?} window={window_size:?} tokens={used_tokens} nerd={nerd} ascii={ascii}: plain={plain:?}"
            );
        } else {
            assert_eq!(
                plain, expected,
                "style={style:?} window={window_size:?} tokens={used_tokens} nerd={nerd} ascii={ascii}"
            );
        }
    }
}

#[test]
fn reasoning_effort_renders_with_hit_region_and_drops_when_narrow_in_plain_and_powerline() {
    let cases = [
        (
            StatusLineStyle::Plain,
            false,
            "Test Model high",
            "Test Model",
            "high",
            12_u16,
            "Test Model",
        ),
        (
            StatusLineStyle::Powerline,
            false,
            " Test Model > high >",
            " Test Model ",
            " high ",
            16_u16,
            " Test Model >",
        ),
        (
            StatusLineStyle::Powerline,
            true,
            " Test Model \u{e0b0} high \u{e0b0}",
            " Test Model ",
            " high ",
            16_u16,
            " Test Model \u{e0b0}",
        ),
    ];

    for (
        style,
        nerd,
        expected_prefix,
        expected_model,
        expected_effort,
        narrow_width,
        expected_narrow_prefix,
    ) in cases
    {
        let cfg =
            StatusLineConfig::with_segments(vec![StatusSegment::model()], vec![]).with_style(style);
        let mut input = sample_input();
        input.glyphs.nerd = nerd;
        input.reasoning_effort = Some("high".to_owned());

        let out = render_statusline_output(&cfg, &input, &BTreeMap::new(), RenderEnv::default());
        let plain = strip_ansi(&out.lines[0]);
        assert!(
            plain.starts_with(expected_prefix),
            "{style:?} nerd={nerd}: plain={plain:?}"
        );
        assert_eq!(out.regions.len(), 2, "{style:?} nerd={nerd}");
        assert_eq!(
            out.regions[0].action,
            HitRegionAction::SlashCommand {
                command: "/model".to_owned(),
            }
        );
        assert_eq!(
            slice_display_cols(&plain, out.regions[0].col, out.regions[0].width),
            expected_model,
            "{style:?} nerd={nerd} model region"
        );
        assert_eq!(
            out.regions[1].action,
            HitRegionAction::SlashCommand {
                command: "/effort".to_owned(),
            }
        );
        assert_eq!(
            slice_display_cols(&plain, out.regions[1].col, out.regions[1].width),
            expected_effort,
            "{style:?} nerd={nerd} effort region"
        );

        let mut narrow = input;
        narrow.width = narrow_width;
        let narrow_out =
            render_statusline_output(&cfg, &narrow, &BTreeMap::new(), RenderEnv::default());
        let narrow_plain = strip_ansi(&narrow_out.lines[0]);
        assert!(
            narrow_plain.starts_with(expected_narrow_prefix),
            "{style:?} narrow: plain={narrow_plain:?}"
        );
        assert!(
            !narrow_plain.contains("high"),
            "{style:?} narrow should drop effort"
        );
        assert_eq!(narrow_out.regions.len(), 1, "{style:?} narrow");
        assert_eq!(
            narrow_out.regions[0].action,
            HitRegionAction::SlashCommand {
                command: "/model".to_owned(),
            }
        );
    }
}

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
        today_cost_usd: None,
        output_tokens_per_sec: None,
        status: "idle".to_owned(),
        session_mode: None,
        active_tasks: None,
        width: 50,
        expanded: true,
        transcript_view: None,
        view_hints: None,
        theme: ThemeInput::default(),
        glyphs: GlyphsInput::default(),
        config: Value::Null,
    }
}

fn collect_mode_matrix_rows() -> Vec<String> {
    let theme = resolve_theme(&ThemeInput::default());
    let modes = [
        ("none", None),
        ("auto", Some(SessionMode::Auto)),
        ("plan", Some(SessionMode::Plan)),
        ("manual", Some(SessionMode::Manual)),
        ("yolo", Some(SessionMode::Yolo)),
    ];

    let mut rows = Vec::new();
    for (style_label, style) in [
        ("pill", StatusLineStyle::Pill),
        ("plain", StatusLineStyle::Plain),
        ("powerline", StatusLineStyle::Powerline),
    ] {
        let cfg = StatusLineConfig::with_segments(
            vec![
                StatusSegment::model(),
                StatusSegment::mode(),
                StatusSegment::context(),
            ],
            vec![StatusSegment::expanded()],
        )
        .with_style(style);
        for (glyph_label, nerd, ascii) in [
            ("unicode", false, false),
            ("nerd", true, false),
            ("ascii", false, true),
        ] {
            for (mode_label, mode) in modes {
                let mut input = sample_input();
                input.width = 56;
                input.expanded = false;
                input.glyphs.nerd = nerd;
                input.glyphs.ascii = ascii;
                input.session_mode = mode;

                let line = render_statusline_line(&cfg, &input, &BTreeMap::new());
                let plain = strip_ansi(&line);
                if ascii || !nerd {
                    assert_no_pua_chrome(&plain);
                }

                let spans = parse_ansi_spans(&line);
                if let Some(mode) = mode {
                    assert_mode_span_style(
                        &spans,
                        style,
                        mode,
                        nerd,
                        ascii,
                        &theme,
                        &format!("{style_label}/{glyph_label}/{mode_label}"),
                    );
                } else {
                    for forbidden in ["Auto", "Plan", "Manual", "YOLO"] {
                        assert!(
                            !plain.contains(forbidden),
                            "session_mode=None must omit {forbidden} in {style_label}/{glyph_label}: {plain:?}"
                        );
                    }
                }

                rows.push(format!(
                    "{style_label:9} {glyph_label:7} {mode_label:6}: |{plain}|"
                ));
            }
        }
    }
    rows
}

pub(super) fn strip_ansi(s: &str) -> String {
    parse_ansi_spans(s)
        .into_iter()
        .map(|span| span.text)
        .collect()
}

pub(super) fn assert_no_pua_chrome(text: &str) {
    for glyph in [
        '\u{e0a0}',
        '\u{e0b0}',
        '\u{e0b1}',
        '\u{e0b2}',
        '\u{e0b3}',
        '\u{e0b4}',
        '\u{e0b6}',
        '\u{f024b}',
        '\u{f062c}',
    ] {
        let code = u32::from(glyph);
        assert!(
            !text.contains(glyph),
            "unexpected Nerd Font PUA glyph U+{code:04X} in {text:?}"
        );
    }
}

fn assert_mode_span_style(
    spans: &[StyledSpan],
    style: StatusLineStyle,
    mode: SessionMode,
    nerd: bool,
    ascii: bool,
    theme: &ResolvedTheme,
    case: &str,
) {
    let label = format_mode_label(mode, ascii);
    let mode_idx = spans
        .iter()
        .position(|s| s.text.contains(label))
        .unwrap_or_else(|| panic!("missing mode span {label:?} for {case}: {spans:?}"));
    let mode_span = &spans[mode_idx];
    let is_yolo = mode == SessionMode::Yolo;
    let expected_text_fg = match mode {
        SessionMode::Auto => theme.muted.fg,
        SessionMode::Plan => theme.border_focused.fg,
        SessionMode::Manual => theme.tool_running.fg,
        SessionMode::Yolo => theme.tool_error.fg,
    };

    match style {
        StatusLineStyle::Pill => {
            let expected_bg = match mode {
                SessionMode::Auto => theme.border.fg,
                SessionMode::Plan => theme.border_focused.fg,
                SessionMode::Manual => theme.tool_running.fg,
                SessionMode::Yolo => theme.tool_error.fg,
            };
            assert_eq!(mode_span.style.bg, expected_bg, "pill bg for {case}");
            assert_eq!(
                mode_span.style.add_effects.contains(Effects::BOLD),
                is_yolo,
                "pill bold for {case}"
            );
        }
        StatusLineStyle::Plain => {
            assert_eq!(mode_span.style.fg, expected_text_fg, "plain fg for {case}");
            assert_eq!(mode_span.style.bg, None, "plain bg for {case}");
            assert_eq!(
                mode_span.style.add_effects.contains(Effects::BOLD),
                is_yolo,
                "plain bold for {case}"
            );
        }
        StatusLineStyle::Powerline => {
            let expected_bg = match mode {
                SessionMode::Auto => theme.border.fg,
                SessionMode::Plan => theme.border_focused.fg,
                SessionMode::Manual => theme.tool_running.fg,
                SessionMode::Yolo => theme.tool_error.fg,
            };
            assert_eq!(mode_span.style.bg, expected_bg, "powerline bg for {case}");
            assert_ne!(
                mode_span.style.fg, expected_bg,
                "powerline contrast for {case}"
            );
            assert_eq!(
                mode_span.style.add_effects.contains(Effects::BOLD),
                is_yolo,
                "powerline bold for {case}"
            );
            if is_yolo {
                let chevron = if !ascii && nerd { "\u{e0b0}" } else { ">" };
                let prev = spans[..mode_idx]
                    .iter()
                    .rev()
                    .find(|s| s.text == chevron)
                    .expect("preceding powerline chevron");
                let next = spans[mode_idx + 1..]
                    .iter()
                    .find(|s| s.text == chevron)
                    .expect("following powerline chevron");
                assert_eq!(
                    prev.style.bg, theme.tool_error.fg,
                    "incoming chevron bg for {case}"
                );
                assert_eq!(
                    next.style.fg, theme.tool_error.fg,
                    "outgoing chevron fg for {case}"
                );
            }
        }
    }
}

fn assert_context_region(
    label: &str,
    cfg: &StatusLineConfig,
    input: &StatusLineInput,
    expected_slice: &str,
) -> (String, SurfaceHitRegion) {
    let expected_action = HitRegionAction::SlashCommand {
        command: "/context".to_owned(),
    };
    let out = render_statusline_output(cfg, input, &BTreeMap::new(), RenderEnv::default());
    assert_eq!(out.lines.len(), 1, "{label}");
    let line = out.lines.into_iter().next().expect("single statusline");
    let plain = strip_ansi(&line);
    let region = out
        .regions
        .into_iter()
        .find(|region| region.action == expected_action)
        .unwrap_or_else(|| panic!("{label}: missing /context hit region in {plain:?}"));
    assert_eq!(region.row, 0, "{label}");
    assert_eq!(region.height, 1, "{label}");
    assert_eq!(region.action, expected_action, "{label}");
    assert_eq!(
        usize::from(region.width),
        expected_slice.width(),
        "{label}: plain={plain:?} region={region:?}"
    );
    assert!(
        usize::from(region.col) + usize::from(region.width) <= plain.width(),
        "{label}: plain={plain:?} region={region:?}"
    );
    assert_eq!(
        slice_display_cols(&plain, region.col, region.width),
        expected_slice,
        "{label}: plain={plain:?} region={region:?}"
    );
    (line, region)
}

pub(super) fn slice_display_cols(text: &str, col: u16, width: u16) -> String {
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
