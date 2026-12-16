use indoc::indoc;
use ratatui::style::{Color, Modifier, Style};

use super::{StyleSpec, Theme, ThemeSource, discover_themes, parse_color, resolve_theme_spec};
use crate::style::config::{
    Density, InputBorderStyle, LayoutSlot, MessagePrefix, resolve_tui_config,
};

#[test]
fn builtin_names_lists_all_curated_palettes() {
    assert_eq!(
        Theme::builtin_names(),
        &[
            "catppuccin-mocha",
            "catppuccin-latte",
            "material-dark",
            "ansi",
        ]
    );
}

#[test]
fn by_name_resolves_builtin_palettes_case_insensitively_and_rejects_unknown() {
    let mocha = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha should load");
    let latte = Theme::by_name("Catppuccin-Latte").expect("catppuccin-latte should load");
    let material = Theme::by_name("material-dark").expect("material-dark should load");
    let ansi = Theme::by_name("ansi").expect("ansi should load");

    assert_eq!(mocha, Theme::default());
    assert_ne!(mocha, latte);
    assert_ne!(mocha, material);
    assert_ne!(mocha, ansi);
    assert_eq!(ansi.message.user_prefix.fg, Some(Color::Cyan));
    assert_eq!(ansi.markdown.link.fg, Some(Color::Cyan));
    assert!(
        ansi.markdown
            .link
            .add_modifier
            .contains(Modifier::UNDERLINED)
    );
    assert_eq!(Theme::by_name("unknown-palette"), None);
}

#[test]
fn from_toml_applies_partial_overrides_and_inherits_remaining() {
    let toml = indoc! {r##"
        inherits = "catppuccin-mocha"

        [message.user_prefix]
        fg = "#ff00aa"
        bold = false
        italic = true

        [chrome.status_bar]
        fg = "white"
        bg = "blue"
        underlined = true

        [markdown.table_border]
        fg = "#112233"

        [code.keyword]
        fg = "#abcdef"
        bold = true

        [code.type]
        fg = "#fedcba"

        [diff.added]
        fg = "#00ff00"
        bg = "#002200"

        [diff.removed]
        fg = "#ff0000"
    "##};

    let theme = Theme::from_toml(toml).expect("valid TOML theme should parse");
    let base = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha should load");

    assert_eq!(
        theme.message.user_prefix.fg,
        Some(Color::Rgb(0xff, 0x00, 0xaa))
    );
    assert!(
        !theme
            .message
            .user_prefix
            .add_modifier
            .contains(Modifier::BOLD)
    );
    assert!(
        theme
            .message
            .user_prefix
            .add_modifier
            .contains(Modifier::ITALIC)
    );
    assert_eq!(theme.chrome.status_bar.fg, Some(Color::White));
    assert_eq!(theme.chrome.status_bar.bg, Some(Color::Blue));
    assert!(
        theme
            .chrome
            .status_bar
            .add_modifier
            .contains(Modifier::UNDERLINED)
    );
    assert_eq!(
        theme.markdown.table_border.fg,
        Some(Color::Rgb(0x11, 0x22, 0x33))
    );
    assert_eq!(theme.code.keyword.fg, Some(Color::Rgb(0xab, 0xcd, 0xef)));
    assert!(theme.code.keyword.add_modifier.contains(Modifier::BOLD));
    assert_eq!(theme.code.type_name.fg, Some(Color::Rgb(0xfe, 0xdc, 0xba)));
    assert_eq!(theme.diff.added.fg, Some(Color::Rgb(0x00, 0xff, 0x00)));
    assert_eq!(theme.diff.added.bg, Some(Color::Rgb(0x00, 0x22, 0x00)));
    assert_eq!(theme.diff.removed.fg, Some(Color::Rgb(0xff, 0x00, 0x00)));

    assert_eq!(theme.message.assistant_body, base.message.assistant_body);
    assert_eq!(theme.markdown.heading, base.markdown.heading);
    assert_eq!(theme.markdown.table_header, base.markdown.table_header);
    assert_eq!(theme.code.string, base.code.string);
    assert_eq!(theme.code.comment, base.code.comment);
    assert_eq!(theme.code.number, base.code.number);
    assert_eq!(theme.diff.removed.bg, base.diff.removed.bg);
}

#[test]
fn from_toml_applies_statusline_overrides_and_leaves_builtin_defaults_unset() {
    let mocha = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha should load");
    assert_eq!(mocha.statusline.model, None);
    assert_eq!(mocha.statusline.expanded, None);
    assert_eq!(mocha.statusline.command, None);

    let toml = indoc! {r##"
        inherits = "catppuccin-mocha"

        [statusline.model]
        fg = "#1e1e2e"
        bg = "#cba6f7"
        bold = false

        [statusline.expanded]
        fg = "yellow"
        dim = true

        [statusline.command]
        fg = "#1e1e2e"
        bg = "#a6e3a1"
        italic = true
    "##};

    let dir = tempfile::tempdir().expect("tempdir");
    let parent_path = dir.path().join("parent.toml");
    let child_path = dir.path().join("child.toml");
    std::fs::write(&parent_path, toml).expect("write parent theme");
    std::fs::write(
        &child_path,
        indoc! {r#"
            inherits = "parent.toml"

            [statusline.model]
            italic = true
        "#},
    )
    .expect("write child theme");

    let theme = Theme::load_file(&parent_path).expect("statusline theme overrides should parse");
    let model = theme.statusline.model.expect("model override");
    assert_eq!(model.fg, Some(Color::Rgb(0x1e, 0x1e, 0x2e)));
    assert_eq!(model.bg, Some(Color::Rgb(0xcb, 0xa6, 0xf7)));
    assert!(model.sub_modifier.contains(Modifier::BOLD));

    let expanded = theme.statusline.expanded.expect("expanded override");
    assert_eq!(expanded.fg, Some(Color::Yellow));
    assert!(expanded.add_modifier.contains(Modifier::DIM));

    let command = theme.statusline.command.expect("command override");
    assert_eq!(command.fg, Some(Color::Rgb(0x1e, 0x1e, 0x2e)));
    assert_eq!(command.bg, Some(Color::Rgb(0xa6, 0xe3, 0xa1)));
    assert!(command.add_modifier.contains(Modifier::ITALIC));

    let child = Theme::load_file(&child_path).expect("child theme should load");
    let merged_model = child.statusline.model.expect("merged model override");
    assert_eq!(merged_model.bg, Some(Color::Rgb(0xcb, 0xa6, 0xf7)));
    assert!(merged_model.add_modifier.contains(Modifier::ITALIC));
}

#[test]
fn from_toml_rejects_unknown_base_and_invalid_colors() {
    let cases = [
        (
            "unknown base",
            indoc! {r#"
                inherits = "solarized"
            "#},
            "unknown inherited theme",
        ),
        (
            "short hex",
            indoc! {r##"
                [markdown.heading]
                fg = "#fff"
            "##},
            "invalid hex color",
        ),
        (
            "non-hex digits",
            indoc! {r##"
                [markdown.heading]
                fg = "#zzzzzz"
            "##},
            "invalid hex color",
        ),
        (
            "unknown ANSI color",
            indoc! {r#"
                [markdown.heading]
                fg = "chartreuse"
            "#},
            "unknown color",
        ),
        (
            "non-table tui section",
            indoc! {r#"
                tui = "invalid"
            "#},
            "invalid type",
        ),
    ];

    for (name, toml, expected) in cases {
        let err = Theme::from_toml(toml).expect_err(name);
        assert!(
            err.to_string().contains(expected),
            "{name}: expected {expected:?} in `{err}`"
        );
    }
}

#[test]
fn load_file_reads_toml_theme_from_disk() {
    let dir = tempfile::tempdir().expect("tempdir should be created");
    let path = dir.path().join("custom.toml");
    let toml = indoc! {r##"
        inherits = "catppuccin-latte"

        [markdown.blockquote]
        fg = "#123456"
        dim = true
    "##};
    std::fs::write(&path, toml).expect("theme file should be written");

    let theme = Theme::load_file(&path).expect("theme file should load");
    let latte = Theme::by_name("catppuccin-latte").expect("catppuccin-latte should load");
    assert_eq!(
        theme.markdown.blockquote.fg,
        Some(Color::Rgb(0x12, 0x34, 0x56))
    );
    assert!(
        theme
            .markdown
            .blockquote
            .add_modifier
            .contains(Modifier::DIM)
    );
    assert_eq!(theme.chrome.border, latte.chrome.border);
}

#[test]
fn style_spec_roundtrips_through_toml_serialization() {
    let spec = StyleSpec {
        fg: Some("#6c7086".to_owned()),
        bold: Some(true),
        ..StyleSpec::default()
    };

    let serialized = toml::to_string(&spec).expect("StyleSpec should serialize");
    let parsed: StyleSpec = toml::from_str(&serialized).expect("StyleSpec should deserialize");
    assert_eq!(parsed, spec);
}

#[test]
fn parse_color_handles_hex_and_named_ansi_colors() {
    assert_eq!(
        parse_color("#1a2b3c").expect("hex should parse"),
        Color::Rgb(0x1a, 0x2b, 0x3c)
    );
    assert_eq!(
        parse_color("dark-gray").expect("dark-gray should parse"),
        Color::DarkGray
    );
    assert_eq!(
        parse_color("light_cyan").expect("light_cyan should parse"),
        Color::LightCyan
    );
    assert_eq!(
        parse_color("reset").expect("reset should parse"),
        Color::Reset
    );
}

#[test]
fn from_toml_parses_theme_tui_defaults_and_user_overrides_win() {
    let theme_toml = indoc! {r#"
        inherits = "catppuccin-mocha"

        [tui.layout]
        slots = ["header", "transcript", "input", "statusline", "hints"]

        [tui.input]
        border = "rounded"
        prompt = "» "

        [tui.chrome]
        density = "normal"
        activity_indicator = true

        [tui.chrome.prefixes]
        user = { first = "▎ ", continuation = "▎ " }
    "#};
    let user_toml = indoc! {r#"
        [input]
        border = "none"

        [chrome]
        density = "compact"
        activity_indicator = false
    "#};

    let theme = Theme::from_toml(theme_toml).expect("theme with [tui] defaults should parse");
    let user_table: toml::Table = toml::from_str(user_toml).expect("user tui table should parse");
    let resolved =
        resolve_tui_config(theme.tui_overrides(), None, &user_table).expect("resolve tui config");

    assert!(theme.tui_overrides().is_some());
    assert_eq!(
        resolved.layout.slots,
        vec![
            LayoutSlot::Header,
            LayoutSlot::Transcript,
            LayoutSlot::Input,
            LayoutSlot::Statusline,
            LayoutSlot::Hints,
        ]
    );
    assert_eq!(resolved.input.border, InputBorderStyle::None);
    assert_eq!(resolved.input.prompt, "» ");
    assert_eq!(resolved.chrome.prefixes.user, MessagePrefix::rail("▎ "));
    assert_eq!(resolved.chrome.density, Density::Compact);
    assert!(!resolved.chrome.activity_indicator);
    assert!(Theme::default().tui_overrides().is_none());
}

#[test]
fn inherits_supports_builtin_and_file_paths_and_detects_cycles() {
    let partial = indoc! {r##"
        inherits = "ansi"

        [message.user_prefix]
        fg = "#00ffaa"

        [tui.input]
        border = "rounded"
    "##};
    let theme = Theme::from_toml(partial).expect("inherits ansi should parse");
    assert_eq!(
        theme.message.user_prefix.fg,
        Some(Color::Rgb(0x00, 0xff, 0xaa))
    );
    let resolved = resolve_tui_config(
        None,
        None,
        theme
            .tui_overrides()
            .expect("inherited [tui] should be present"),
    )
    .expect("resolve inherited tui");
    assert_eq!(resolved.input.border, InputBorderStyle::Rounded);
    assert_eq!(resolved.chrome.density, Density::Normal);

    let dir = tempfile::tempdir().expect("tempdir should be created");
    let parent_path = dir.path().join("parent.toml");
    let child_path = dir.path().join("child.toml");
    std::fs::write(
        &parent_path,
        indoc! {r#"
            inherits = "catppuccin-mocha"

            [tui.chrome]
            density = "compact"
        "#},
    )
    .expect("write parent theme");
    std::fs::write(
        &child_path,
        indoc! {r#"
            inherits = "parent.toml"

            [tui.input]
            border = "none"
        "#},
    )
    .expect("write child theme");

    let child = Theme::load_file(&child_path).expect("child theme should load");
    let child_tui = resolve_tui_config(
        None,
        None,
        child.tui_overrides().expect("child should inherit [tui]"),
    )
    .expect("resolve child tui");
    assert_eq!(child_tui.chrome.density, Density::Compact);
    assert_eq!(child_tui.input.border, InputBorderStyle::None);

    let cycle_a = dir.path().join("a.toml");
    let cycle_b = dir.path().join("b.toml");
    std::fs::write(&cycle_a, r#"inherits = "b.toml""#).expect("write a.toml");
    std::fs::write(&cycle_b, r#"inherits = "a.toml""#).expect("write b.toml");

    let err = Theme::load_file(&cycle_a).expect_err("inheritance cycle must fail");
    assert!(err.to_string().contains("cycle"));
}

#[test]
fn builtin_palettes_define_table_and_syntax_highlight_tokens() {
    for name in Theme::builtin_names() {
        let theme = Theme::by_name(name).expect("built-in palette should load");
        let tokens = [
            ("message.user_prefix", theme.message.user_prefix),
            ("message.thinking_prefix", theme.message.thinking_prefix),
            ("message.assistant_prefix", theme.message.assistant_prefix),
            ("markdown.link", theme.markdown.link),
            ("markdown.table_border", theme.markdown.table_border),
            ("markdown.table_header", theme.markdown.table_header),
            ("code.keyword", theme.code.keyword),
            ("code.string", theme.code.string),
            ("code.comment", theme.code.comment),
            ("code.number", theme.code.number),
            ("code.type", theme.code.type_name),
            ("diff.added", theme.diff.added),
            ("diff.removed", theme.diff.removed),
        ];

        for (token, style) in tokens {
            assert_ne!(
                style,
                Style::default(),
                "palette `{name}` should define style for `{token}`"
            );
        }
        assert!(
            !theme
                .message
                .thinking_prefix
                .add_modifier
                .contains(Modifier::ITALIC),
            "palette `{name}` message.thinking_prefix should not force italic"
        );
    }
}

#[test]
fn rgb_palettes_do_not_inherit_ansi_modifiers() {
    for name in ["catppuccin-mocha", "catppuccin-latte", "material-dark"] {
        let theme = Theme::by_name(name).expect("rgb palette should load");
        assert!(
            !theme.chrome.border.add_modifier.contains(Modifier::DIM),
            "{name} chrome.border should not inherit DIM from ansi.toml"
        );
        assert!(
            !theme.chrome.muted.add_modifier.contains(Modifier::DIM),
            "{name} chrome.muted should not inherit DIM from ansi.toml"
        );
        assert!(
            !theme.code.keyword.add_modifier.contains(Modifier::BOLD),
            "{name} code.keyword should not inherit BOLD from ansi.toml"
        );
        assert!(
            theme.diff.added.bg.is_some() && theme.diff.removed.bg.is_some(),
            "{name} diff slots should define subtle background tints"
        );
    }
}

#[test]
fn ansi_palette_diff_slots_omit_background_colors() {
    let ansi = Theme::by_name("ansi").expect("ansi palette should load");
    assert_eq!(ansi.diff.added.fg, Some(Color::Green));
    assert_eq!(ansi.diff.added.bg, None);
    assert_eq!(ansi.diff.removed.fg, Some(Color::Red));
    assert_eq!(ansi.diff.removed.bg, None);
}

#[test]
fn discover_themes_lists_builtins_then_sorted_custom_toml_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("zebra.toml"), "").expect("write zebra");
    std::fs::write(dir.path().join("alpha.toml"), "").expect("write alpha");
    std::fs::write(dir.path().join("notes.txt"), "ignored").expect("write txt");
    std::fs::create_dir(dir.path().join("nested.toml")).expect("create subdir");

    let entries = discover_themes(Some(dir.path()));
    let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "catppuccin-mocha",
            "catppuccin-latte",
            "material-dark",
            "ansi",
            "alpha",
            "zebra",
        ]
    );
    assert!(matches!(entries[0].source, ThemeSource::BuiltIn));
    assert!(matches!(entries[4].source, ThemeSource::Custom(_)));
    assert!(entries[4].is_custom());
    assert!(!entries[0].is_custom());
}

#[test]
fn resolve_theme_spec_handles_builtin_custom_stem_path_and_unknown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let custom_path = dir.path().join("solar.toml");
    std::fs::write(
        &custom_path,
        indoc! {r##"
            inherits = "catppuccin-mocha"

            [message.user_prefix]
            fg = "#123456"
        "##},
    )
    .expect("write solar theme");

    let (name, theme, config_value) =
        resolve_theme_spec("Catppuccin-Latte", Some(dir.path()), true).expect("resolve builtin");
    assert_eq!(name, "catppuccin-latte");
    assert_eq!(config_value, "catppuccin-latte");
    assert_eq!(theme, Theme::by_name("catppuccin-latte").unwrap());

    let (name, theme, config_value) =
        resolve_theme_spec("solar", Some(dir.path()), true).expect("resolve custom stem");
    assert_eq!(name, "solar");
    assert_eq!(config_value, "solar");
    assert_eq!(
        theme.message.user_prefix.fg,
        Some(Color::Rgb(0x12, 0x34, 0x56))
    );

    let (_, _, fallback_value) =
        resolve_theme_spec("solar", Some(dir.path()), false).expect("resolve fallback custom stem");
    assert_eq!(fallback_value, custom_path.display().to_string());

    let path_str = custom_path.display().to_string();
    let (name, theme, config_value) =
        resolve_theme_spec(&path_str, None, true).expect("resolve direct path");
    assert_eq!(name, "solar");
    assert_eq!(config_value, path_str);
    assert_eq!(
        theme.message.user_prefix.fg,
        Some(Color::Rgb(0x12, 0x34, 0x56))
    );

    let path_without_ext = custom_path.with_extension("").display().to_string();
    assert!(
        resolve_theme_spec(&path_without_ext, Some(dir.path()), true).is_err(),
        "path with separators must not resolve through themes_dir bare-stem lookup"
    );

    let err = resolve_theme_spec("missing", Some(dir.path()), true).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("unknown theme `missing`"), "{msg}");
    assert!(msg.contains("solar"), "{msg}");

    let shadow_path = dir.path().join("ansi.toml");
    std::fs::write(&shadow_path, "").expect("write shadow theme");
    let entries = discover_themes(Some(dir.path()));
    let shadow_entry = entries
        .iter()
        .find(|entry| entry.name == "ansi" && entry.is_custom())
        .expect("shadow custom entry");
    assert_eq!(
        shadow_entry.config_value(true),
        shadow_path.display().to_string()
    );
    let solar_entry = entries
        .iter()
        .find(|entry| entry.name == "solar")
        .expect("solar custom entry");
    assert_eq!(solar_entry.config_value(true), "solar");
    assert_eq!(
        solar_entry.config_value(false),
        custom_path.display().to_string()
    );
}
