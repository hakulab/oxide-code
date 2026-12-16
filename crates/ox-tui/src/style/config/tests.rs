use std::path::{Path, PathBuf};

use indoc::{formatdoc, indoc};

use super::{
    Density, GlyphFrames, InputBorderStyle, LayoutSlot, MessagePrefix, TaskStripSegment, TuiConfig,
    builtin_tui_preset_names, load_builtin_tui_preset, load_tui_preset_file,
    load_tui_preset_from_toml, resolve_tui_config,
};

#[test]
fn resolve_empty_tables_matches_default_config() {
    assert_eq!(
        TuiConfig::default(),
        resolve_tui_config(None, None, &toml::Table::new()).expect("resolve default config")
    );
}

#[test]
fn builtin_presets_load_and_layer_cleanly() {
    assert_eq!(builtin_tui_preset_names(), &["default", "ascii", "nerd"]);
    assert!(load_builtin_tui_preset("unknown").is_none());

    let cases = [
        (
            "default",
            "❯ ",
            MessagePrefix::simple("❯ "),
            MessagePrefix::rail("▎ "),
            MessagePrefix::simple(""),
            MessagePrefix::simple("· "),
            "▸",
            "▾",
            " · ",
            Density::Normal,
        ),
        (
            "ascii",
            "> ",
            MessagePrefix::simple("> "),
            MessagePrefix::rail("| "),
            MessagePrefix::simple(""),
            MessagePrefix::simple("- "),
            ">",
            "v",
            " | ",
            Density::Normal,
        ),
        (
            " ASCII ",
            "> ",
            MessagePrefix::simple("> "),
            MessagePrefix::rail("| "),
            MessagePrefix::simple(""),
            MessagePrefix::simple("- "),
            ">",
            "v",
            " | ",
            Density::Normal,
        ),
        (
            "nerd",
            "❯ ",
            MessagePrefix::simple("❯ "),
            MessagePrefix::rail("▎ "),
            MessagePrefix::simple(""),
            MessagePrefix::simple("· "),
            "\u{f196}",
            "\u{f147}",
            " · ",
            Density::Normal,
        ),
    ];

    for (
        name,
        prompt,
        user_prefix,
        thinking_prefix,
        assistant_prefix,
        system_prefix,
        tool_collapsed,
        tool_expanded,
        sep,
        density,
    ) in cases
    {
        let preset = load_builtin_tui_preset(name).expect("built-in preset should load");
        let resolved =
            resolve_tui_config(None, Some(&preset), &toml::Table::new()).expect("resolve preset");
        assert_eq!(resolved.input.prompt, prompt, "{name}");
        assert_eq!(resolved.chrome.prefixes.user, user_prefix, "{name}");
        assert_eq!(resolved.chrome.prefixes.thinking, thinking_prefix, "{name}");
        assert_eq!(
            resolved.chrome.prefixes.assistant, assistant_prefix,
            "{name}"
        );
        assert_eq!(resolved.chrome.prefixes.system, system_prefix, "{name}");
        assert_eq!(resolved.glyphs.tool_collapsed, tool_collapsed, "{name}");
        assert_eq!(resolved.glyphs.tool_expanded, tool_expanded, "{name}");
        assert_eq!(resolved.glyphs.status_separator, sep, "{name}");
        assert_eq!(resolved.glyphs.tool_running, None, "{name}");
        assert_eq!(
            resolved.glyphs.tool_running_frame(0),
            resolved.glyphs.spinner_frame(0),
            "{name}"
        );
        assert_eq!(resolved.chrome.density, density, "{name}");
    }
}

#[test]
fn glyph_frames_parsing_cycling_and_fallbacks() {
    let single_table: toml::Table = toml::from_str(indoc! {r#"
        [glyphs]
        spinner = "*"
        tool_running = "⏳"
    "#})
    .expect("single-string glyph frames should parse");
    let single = resolve_tui_config(None, None, &single_table).expect("resolve single");
    assert_eq!(single.glyphs.spinner, GlyphFrames::Single("*".into()));
    assert_eq!(
        single.glyphs.tool_running,
        Some(GlyphFrames::Single("⏳".into()))
    );
    for tick in 0..4 {
        assert_eq!(single.glyphs.spinner_frame(tick), "*");
        assert_eq!(single.glyphs.tool_running_frame(tick), "⏳");
    }

    let array_table: toml::Table = toml::from_str(indoc! {r#"
        [glyphs]
        spinner = [".", "..", "..."]
        tool_running = ["◐", "◓", "◑", "◒"]
    "#})
    .expect("array glyph frames should parse");
    let array = resolve_tui_config(None, None, &array_table).expect("resolve array");
    for (tick, expected) in [".", "..", "...", "."].into_iter().enumerate() {
        assert_eq!(array.glyphs.spinner_frame(tick), expected);
    }
    for (tick, expected) in ["◐", "◓", "◑", "◒", "◐"].into_iter().enumerate() {
        assert_eq!(array.glyphs.tool_running_frame(tick), expected);
    }

    for empty in [
        GlyphFrames::Single(String::new()),
        GlyphFrames::Frames(Vec::new()),
        GlyphFrames::Frames(vec![String::new(), String::new()]),
    ] {
        assert!(empty.is_empty());
        assert_eq!(empty.frame(0), None);
    }

    let empty_table: toml::Table = toml::from_str(indoc! {"
        [glyphs]
        spinner = []
        tool_running = []
    "})
    .expect("empty glyph frame arrays should parse");
    let fallback = resolve_tui_config(None, None, &empty_table).expect("resolve empty");
    assert_eq!(fallback.glyphs.spinner_frame(0), "...");
    assert_eq!(fallback.glyphs.tool_running_frame(0), "...");

    let inherit_table: toml::Table = toml::from_str(indoc! {r#"
        [glyphs]
        spinner = ["a", "b"]
        tool_running = ""
    "#})
    .expect("empty tool_running override should parse");
    let inherited = resolve_tui_config(None, None, &inherit_table).expect("resolve inherit");
    assert_eq!(inherited.glyphs.tool_running_frame(0), "a");
    assert_eq!(inherited.glyphs.tool_running_frame(1), "b");

    let nerd_table = load_builtin_tui_preset("nerd").expect("nerd preset");
    let nerd =
        resolve_tui_config(None, Some(&nerd_table), &toml::Table::new()).expect("resolve nerd");
    assert!(nerd.glyphs.is_nerd());
    assert!(!nerd.glyphs.is_ascii());
    let expected_nerd = [
        "\u{ee06}", "\u{ee07}", "\u{ee08}", "\u{ee09}", "\u{ee0a}", "\u{ee0b}", "\u{ee06}",
    ];
    for (tick, expected) in expected_nerd.into_iter().enumerate() {
        assert_eq!(nerd.glyphs.spinner_frame(tick), expected);
        assert_eq!(nerd.glyphs.tool_running_frame(tick), expected);
    }

    let ascii_table = load_builtin_tui_preset("ascii").expect("ascii preset");
    let ascii =
        resolve_tui_config(None, Some(&ascii_table), &toml::Table::new()).expect("resolve ascii");
    assert!(ascii.glyphs.is_ascii());
    assert!(ascii.chrome.prefixes.is_ascii());
    assert!(!ascii.glyphs.is_nerd());
    for (tick, expected) in ["|", "/", "-", "\\", "|"].into_iter().enumerate() {
        assert_eq!(ascii.glyphs.spinner_frame(tick), expected);
        assert_eq!(ascii.glyphs.tool_running_frame(tick), expected);
    }
}

#[test]
fn user_overrides_take_precedence_over_preset_and_theme_defaults() {
    let theme_toml = indoc! {r#"
        [layout]
        slots = ["header", "transcript", "input", "statusline"]

        [input]
        border = "rounded"
        prompt = "» "

        [chrome]
        density = "compact"

        [chrome.prefixes]
        assistant = "ox> "
    "#};
    let user_toml = indoc! {r#"
        [input]
        border = "none"

        [chrome]
        activity_indicator = false

        [chrome.prefixes]
        system = ""

        [glyphs]
        tool_ok = "OK"
    "#};

    let theme_table: toml::Table =
        toml::from_str(theme_toml).expect("theme tui table should parse");
    let preset_table = load_builtin_tui_preset("ascii").expect("ascii preset should load");
    let user_table: toml::Table = toml::from_str(user_toml).expect("user tui table should parse");

    let resolved = resolve_tui_config(Some(&theme_table), Some(&preset_table), &user_table)
        .expect("resolve layered config");
    assert_eq!(resolved.glyphs.tool_collapsed, ">");
    assert_eq!(
        resolved.layout.slots,
        vec![
            LayoutSlot::Header,
            LayoutSlot::Transcript,
            LayoutSlot::Input,
            LayoutSlot::Statusline,
        ]
    );
    assert_eq!(resolved.input.prompt, "> ");
    assert_eq!(resolved.chrome.prefixes.user, MessagePrefix::simple("> "));
    assert_eq!(resolved.chrome.prefixes.thinking, MessagePrefix::rail("| "));
    assert_eq!(
        resolved.chrome.prefixes.assistant,
        MessagePrefix::simple("ox> ")
    );
    assert_eq!(resolved.chrome.prefixes.system, MessagePrefix::simple(""));
    assert_eq!(resolved.chrome.density, Density::Compact);
    assert_eq!(resolved.input.border, InputBorderStyle::None);
    assert!(!resolved.chrome.activity_indicator);
    assert_eq!(resolved.glyphs.tool_ok, "OK");
}

#[test]
fn load_tui_preset_file_inherits_relative_parent_chain() {
    let dir = tempfile::tempdir().expect("tempdir");
    _ = write_base_preset(dir.path());
    let rel_child = dir.path().join("rel-child.toml");
    std::fs::write(
        &rel_child,
        indoc! {r#"
            inherits = "base.toml"

            [glyphs]
            tool_ok = "YES"
        "#},
    )
    .expect("write rel-child.toml");

    let rel_resolved = resolve_tui_config(
        None,
        Some(&load_tui_preset_file(&rel_child).expect("relative inherits should load")),
        &toml::Table::new(),
    )
    .expect("resolve relative preset");
    assert_eq!(
        rel_resolved.chrome.prefixes.thinking,
        MessagePrefix::rail("| ")
    );
    assert_eq!(rel_resolved.chrome.density, Density::Compact);
    assert_eq!(rel_resolved.glyphs.tool_ok, "YES");
}

#[test]
fn load_tui_preset_file_inherits_absolute_parent_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = write_base_preset(dir.path()).display().to_string();
    let abs_child = dir.path().join("abs-child.toml");
    std::fs::write(
        &abs_child,
        formatdoc! {r#"
            inherits = {base:?}

            [input]
            prompt = ">> "
        "#},
    )
    .expect("write abs-child.toml");

    let abs_resolved = resolve_tui_config(
        None,
        Some(&load_tui_preset_file(&abs_child).expect("absolute inherits should load")),
        &toml::Table::new(),
    )
    .expect("resolve absolute preset");
    assert_eq!(
        abs_resolved.chrome.prefixes.thinking,
        MessagePrefix::rail("| ")
    );
    assert_eq!(abs_resolved.input.prompt, ">> ");
}

#[test]
fn load_tui_preset_file_detects_mutual_and_self_inheritance_cycles() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cycle_a = dir.path().join("cycle-a.toml");
    let cycle_b = dir.path().join("cycle-b.toml");
    std::fs::write(
        &cycle_a,
        indoc! {r#"
            inherits = "cycle-b.toml"
        "#},
    )
    .expect("write cycle-a.toml");
    std::fs::write(
        &cycle_b,
        indoc! {r#"
            inherits = "cycle-a.toml"
        "#},
    )
    .expect("write cycle-b.toml");

    let cycle_err = load_tui_preset_file(&cycle_a).unwrap_err();
    assert!(cycle_err.to_string().contains("cycle"));

    let self_cycle = dir.path().join("self-cycle.toml");
    std::fs::write(
        &self_cycle,
        indoc! {r#"
            inherits = "self-cycle.toml"
        "#},
    )
    .expect("write self-cycle.toml");
    let self_cycle_err = load_tui_preset_file(&self_cycle).unwrap_err();
    assert!(self_cycle_err.to_string().contains("cycle"));
}

#[test]
fn load_tui_preset_from_toml_rejects_unknown_inherited_preset() {
    let missing_parent_err = load_tui_preset_from_toml(indoc! {r#"
        inherits = "missing-parent.toml"
    "#})
    .unwrap_err();
    assert!(
        missing_parent_err
            .to_string()
            .contains("unknown inherited TUI preset")
    );
}

#[test]
fn load_tui_preset_file_errors_on_unreadable_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let unreadable_err = load_tui_preset_file(dir.path().join("nope.toml")).unwrap_err();
    assert!(
        unreadable_err
            .to_string()
            .contains("failed to read TUI preset file")
    );
}

#[test]
fn tui_config_rejects_unknown_fields() {
    let valid = toml::to_string(&TuiConfig::default()).expect("serialize default TuiConfig");

    let top_level_unknown = format!("{valid}\nextra_top_level = true\n");
    let err = toml::from_str::<TuiConfig>(&top_level_unknown)
        .expect_err("unknown top-level field must be rejected");
    assert!(err.to_string().contains("unknown field"));

    let nested_unknown = valid.replace("[layout]\n", "[layout]\nextra_nested = 1\n");
    let err = toml::from_str::<TuiConfig>(&nested_unknown)
        .expect_err("unknown nested field must be rejected");
    assert!(err.to_string().contains("unknown field"));
}

#[test]
fn hints_overrides_apply_from_preset_and_user_table() {
    let preset = load_tui_preset_from_toml(indoc! {"
        [hints]
        max_shows_per_hint = 5
        cooldown_secs = 3600
    "})
    .expect("preset with hints should parse");
    let user: toml::Table = toml::from_str(indoc! {"
        [hints]
        enabled = false
        min_interval_secs = 60
    "})
    .expect("user hints table should parse");

    let resolved = resolve_tui_config(None, Some(&preset), &user).expect("resolve hints");
    assert!(!resolved.hints.enabled);
    assert_eq!(resolved.hints.max_shows_per_hint, 5);
    assert_eq!(resolved.hints.cooldown_secs, 3600);
    assert_eq!(resolved.hints.min_interval_secs, 60);
}

#[test]
fn chord_timeout_ms_defaults_overrides_and_clamps_to_minimum() {
    assert_eq!(TuiConfig::default().input.chord_timeout_ms, 500);

    let custom: toml::Table = toml::from_str(indoc! {"
        [input]
        chord_timeout_ms = 750
    "})
    .expect("custom chord_timeout_ms table should parse");
    let resolved = resolve_tui_config(None, None, &custom).expect("resolve custom chord timeout");
    assert_eq!(resolved.input.chord_timeout_ms, 750);

    let clamped_table: toml::Table = toml::from_str(indoc! {"
        [input]
        chord_timeout_ms = 10
    "})
    .expect("small chord_timeout_ms table should parse");
    let clamped =
        resolve_tui_config(None, None, &clamped_table).expect("resolve clamped chord timeout");
    assert_eq!(clamped.input.chord_timeout_ms, 50);
}

#[test]
fn prefix_table_override_replaces_role_atomically() {
    let user: toml::Table = toml::from_str(indoc! {r#"
        [chrome.prefixes]
        thinking = { first = "| " }
    "#})
    .expect("prefix override table should parse");

    let resolved = resolve_tui_config(None, None, &user).expect("resolve prefix override");
    assert_eq!(
        resolved.chrome.prefixes.thinking,
        MessagePrefix::Detailed {
            first: "| ".into(),
            continuation: None,
        }
    );
    assert_eq!(resolved.chrome.prefixes.thinking.continuation(), "  ");
    assert_eq!(resolved.chrome.prefixes.user, MessagePrefix::simple("❯ "));
}

#[test]
fn resolve_tui_config_deduplicates_task_segments_preserving_order() {
    let user: toml::Table = toml::from_str(indoc! {r#"
        [tasks]
        segments = ["summary", "elapsed", "summary", "model", "elapsed"]
    "#})
    .expect("tasks table should parse");

    let resolved = resolve_tui_config(None, None, &user).expect("resolve tasks config");
    assert_eq!(
        resolved.tasks.segments,
        vec![
            TaskStripSegment::Summary,
            TaskStripSegment::Elapsed,
            TaskStripSegment::Model,
        ]
    );
    assert_eq!(resolved.tasks.max_visible, 5);

    let clamped_table: toml::Table = toml::from_str(indoc! {"
        [tasks]
        max_visible = 0
    "})
    .expect("zero max_visible table should parse");
    let clamped = resolve_tui_config(None, None, &clamped_table).expect("resolve clamped tasks");
    assert_eq!(clamped.tasks.max_visible, 1);

    let custom_table: toml::Table = toml::from_str(indoc! {"
        [tasks]
        max_visible = 3
    "})
    .expect("custom max_visible table should parse");
    let custom = resolve_tui_config(None, None, &custom_table).expect("resolve custom tasks");
    assert_eq!(custom.tasks.max_visible, 3);
}

fn write_base_preset(dir: &Path) -> PathBuf {
    let base_path = dir.join("base.toml");
    std::fs::write(
        &base_path,
        indoc! {r#"
            inherits = "ascii"

            [chrome]
            density = "compact"
        "#},
    )
    .expect("write base.toml");
    base_path
}
