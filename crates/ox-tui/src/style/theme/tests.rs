use indoc::indoc;
use ratatui::style::{Color, Modifier, Style};

use super::{MarkdownThemePatch, StatusLineThemePatch, StyleSpec, Theme, ThemePatch, parse_color};
use crate::style::config::{
    Density, InputBorderStyle, LayoutSlot, MessagePrefix, TuiConfigPatch, resolve_tui_config,
};

#[test]
fn default_theme_sets_distinct_semantic_styles() {
    let theme = Theme::default();
    assert_eq!(
        theme.message.user_prefix.fg,
        Some(Color::Rgb(0x74, 0xc7, 0xec))
    );
    assert_eq!(
        theme.message.user_body.fg,
        Some(Color::Rgb(0xcd, 0xd6, 0xf4))
    );
    assert!(
        !theme
            .message
            .thinking_prefix
            .add_modifier
            .contains(Modifier::ITALIC)
    );
    assert_eq!(
        theme.message.assistant_prefix.fg,
        Some(Color::Rgb(0xa6, 0xe3, 0xa1))
    );
    assert!(
        theme
            .message
            .assistant_prefix
            .add_modifier
            .contains(Modifier::BOLD)
    );
    assert_eq!(theme.tool.error.fg, Some(Color::Rgb(0xf3, 0x8b, 0xa8)));
    assert_eq!(
        theme.chrome.status_bar.bg,
        Some(Color::Rgb(0x31, 0x32, 0x44))
    );
    assert_eq!(
        theme.markdown.inline_code.bg,
        Some(Color::Rgb(0x31, 0x32, 0x44))
    );
    assert_eq!(theme.markdown.link.fg, Some(Color::Rgb(0x89, 0xb4, 0xfa)));
    assert!(
        theme
            .markdown
            .link
            .add_modifier
            .contains(Modifier::UNDERLINED)
    );
}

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
fn by_name_resolves_builtin_palettes_and_rejects_unknown() {
    let mocha = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha should load");
    let latte = Theme::by_name("Catppuccin-Latte").expect("catppuccin-latte should load");
    let material = Theme::by_name("material-dark").expect("material-dark should load");
    let ansi = Theme::by_name("ansi").expect("ansi should load");

    assert_eq!(mocha, Theme::default());
    assert_eq!(
        mocha.chrome.border_focused.fg,
        Some(Color::Rgb(0xb4, 0xbe, 0xfe))
    );
    assert_eq!(
        mocha.chrome.status_bar.bg,
        Some(Color::Rgb(0x31, 0x32, 0x44))
    );
    assert_eq!(
        latte.chrome.border_focused.fg,
        Some(Color::Rgb(0x72, 0x87, 0xfd))
    );
    assert_eq!(
        latte.chrome.status_bar.bg,
        Some(Color::Rgb(0xcc, 0xd0, 0xda))
    );
    assert_eq!(
        material.chrome.border_focused.fg,
        Some(Color::Rgb(0xd0, 0xbc, 0xff))
    );
    assert_eq!(
        material.markdown.link.fg,
        Some(Color::Rgb(0xa8, 0xc7, 0xfa))
    );
    assert_eq!(ansi.message.user_prefix.fg, Some(Color::Cyan));
    assert_eq!(ansi.markdown.link.fg, Some(Color::Cyan));
    assert!(
        ansi.markdown
            .link
            .add_modifier
            .contains(Modifier::UNDERLINED)
    );
    assert_ne!(mocha, latte);
    assert_ne!(mocha, material);
    assert_ne!(mocha, ansi);
    assert_eq!(Theme::by_name("unknown-palette"), None);
}

#[test]
fn from_toml_applies_partial_overrides_on_base_palette() {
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
    "##};

    let theme = Theme::from_toml(toml).expect("valid TOML theme should parse");
    let mocha = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha should load");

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

    assert_eq!(theme.message.assistant_body, mocha.message.assistant_body);
    assert_eq!(theme.markdown.heading, mocha.markdown.heading);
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

    let mut theme = Theme::from_toml(toml).expect("statusline theme overrides should parse");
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

    let child_patch = ThemePatch {
        statusline: Some(StatusLineThemePatch {
            model: Some(StyleSpec {
                italic: Some(true),
                ..StyleSpec::default()
            }),
            ..StatusLineThemePatch::default()
        }),
        ..ThemePatch::default()
    };
    theme.apply(&child_patch).expect("child patch should apply");
    let merged_model = theme.statusline.model.expect("merged model override");
    assert_eq!(merged_model.bg, Some(Color::Rgb(0xcb, 0xa6, 0xf7)));
    assert!(merged_model.add_modifier.contains(Modifier::ITALIC));
}

#[test]
fn from_toml_rejects_unknown_base_and_invalid_hex() {
    let bad_base = indoc! {r#"
        inherits = "solarized"
    "#};
    let err = Theme::from_toml(bad_base).expect_err("unknown parent should fail");
    assert!(err.to_string().contains("unknown inherited theme"));

    let short_hex = indoc! {r##"
        [markdown.heading]
        fg = "#fff"
    "##};
    let err = Theme::from_toml(short_hex).expect_err("short hex should fail");
    assert!(err.to_string().contains("invalid hex color"));

    let non_hex = indoc! {r##"
        [markdown.heading]
        fg = "#zzzzzz"
    "##};
    let err = Theme::from_toml(non_hex).expect_err("non-hex digits should fail");
    assert!(err.to_string().contains("invalid hex color"));

    let unknown_name = indoc! {r#"
        [markdown.heading]
        fg = "chartreuse"
    "#};
    let err = Theme::from_toml(unknown_name).expect_err("unknown ANSI color should fail");
    assert!(err.to_string().contains("unknown color"));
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
fn theme_patch_roundtrips_through_toml_serialization() {
    let patch = ThemePatch {
        inherits: Some("catppuccin-mocha".to_owned()),
        markdown: Some(MarkdownThemePatch {
            rule: Some(StyleSpec {
                fg: Some("#6c7086".to_owned()),
                ..StyleSpec::default()
            }),
            ..MarkdownThemePatch::default()
        }),
        ..ThemePatch::default()
    };

    let serialized = toml::to_string(&patch).expect("ThemePatch should serialize");
    let parsed: ThemePatch = toml::from_str(&serialized).expect("ThemePatch should deserialize");
    assert_eq!(parsed, patch);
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
    let user_patch: TuiConfigPatch =
        toml::from_str(user_toml).expect("user tui patch should parse");
    let resolved = resolve_tui_config(theme.tui_overrides(), None, &user_patch);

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
}

#[test]
fn default_theme_defers_tui_defaults_to_tui_preset() {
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
    );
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
    );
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
fn from_toml_overrides_table_and_code_tokens_and_inherits_remaining() {
    let toml = indoc! {r##"
        inherits = "catppuccin-mocha"

        [markdown.table_border]
        fg = "#112233"

        [code.keyword]
        fg = "#abcdef"
        bold = true

        [code.type]
        fg = "#fedcba"
    "##};

    let theme = Theme::from_toml(toml).expect("partial override TOML should parse");
    let base = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha should load");

    assert_eq!(
        theme.markdown.table_border.fg,
        Some(Color::Rgb(0x11, 0x22, 0x33))
    );
    assert_eq!(theme.code.keyword.fg, Some(Color::Rgb(0xab, 0xcd, 0xef)));
    assert!(theme.code.keyword.add_modifier.contains(Modifier::BOLD));
    assert_eq!(theme.code.type_name.fg, Some(Color::Rgb(0xfe, 0xdc, 0xba)));

    assert_eq!(theme.markdown.table_header, base.markdown.table_header);
    assert_eq!(theme.code.string, base.code.string);
    assert_eq!(theme.code.comment, base.code.comment);
    assert_eq!(theme.code.number, base.code.number);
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
fn from_toml_overrides_diff_tokens() {
    let toml = indoc! {r##"
        inherits = "catppuccin-mocha"

        [diff.added]
        fg = "#00ff00"
        bg = "#002200"

        [diff.removed]
        fg = "#ff0000"
    "##};

    let theme = Theme::from_toml(toml).expect("diff overrides should parse");
    let base = Theme::by_name("catppuccin-mocha").expect("catppuccin-mocha should load");
    assert_eq!(theme.diff.added.fg, Some(Color::Rgb(0x00, 0xff, 0x00)));
    assert_eq!(theme.diff.added.bg, Some(Color::Rgb(0x00, 0x22, 0x00)));
    assert_eq!(theme.diff.removed.fg, Some(Color::Rgb(0xff, 0x00, 0x00)));
    assert_eq!(theme.diff.removed.bg, base.diff.removed.bg);
}
