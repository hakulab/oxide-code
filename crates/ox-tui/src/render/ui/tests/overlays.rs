use crossterm::event::KeyCode;
use insta::assert_snapshot;
use unicode_width::UnicodeWidthStr as _;

use super::{
    key, render_buffer, render_snapshot, render_snapshot_matrix, render_to_string, row_text,
    type_text,
};
use crate::app::App;
use crate::input::overlay::Overlay;
use crate::input::trigger::{ActiveTrigger, TriggerCandidate};
use crate::style::config::TuiConfigPatch;
use crate::style::config::{TuiConfig, load_builtin_tui_preset, resolve_tui_config};

fn candidate(
    label: &str,
    insert_text: &str,
    description: &str,
    source_tag: &'static str,
) -> TriggerCandidate {
    TriggerCandidate {
        label: label.to_owned(),
        insert_text: insert_text.to_owned(),
        description: description.to_owned(),
        source_tag,
    }
}

#[test]
fn render_displays_inline_overlays_between_transcript_and_input() {
    let mut app = App::new("gemini-4-hydrogen");
    app.open_overlay(Overlay::select(
        "Model",
        vec!["gemini-4-hydrogen".into(), "gpt-6.2".into()],
    ));
    let select = render_snapshot(&app, 90, 16);

    type_text(&mut app, "gpt");
    let select_filtered = render_snapshot(&app, 90, 16);

    app.open_overlay(Overlay::confirm("Clear", "Discard history?"));
    let confirm = render_snapshot(&app, 90, 16);

    app.open_overlay(Overlay::input("Tag"));
    let input = render_snapshot(&app, 90, 16);

    assert_snapshot!(render_snapshot_matrix([
        ("select", select),
        ("select_filtered", select_filtered),
        ("confirm", confirm),
        ("input", input),
    ]));
}

#[test]
fn render_confirm_overlay_renders_markdown_inline_code_and_wraps() {
    let mut app = App::new("gemini-4-hydrogen");
    app.open_overlay(Overlay::confirm(
        "Approve tool execution",
        "Allow `bash` to run `cargo test -p ox-tui --test tui_previews`?",
    ));

    let buf = render_buffer(&app, 90, 16);

    let msg_y = (0..buf.area.height)
        .find(|&y| row_text(&buf, y).contains("Allow bash to run"))
        .expect("rendered confirm message row");
    let msg_line = row_text(&buf, msg_y);
    assert!(
        !msg_line.contains('`'),
        "confirm message should not show raw backticks:\n{msg_line}"
    );
    assert!(msg_line.contains("cargo test -p ox-tui --test tui_previews"));

    let title_style = app.theme().overlay.title;
    let code_style = app.theme().markdown.inline_code;
    let allow_byte = msg_line.find("Allow").expect("Allow text");
    let bash_byte = msg_line.find("bash").expect("bash inline code");
    let allow_x = u16::try_from(msg_line[..allow_byte].width()).expect("fits u16");
    let bash_x = u16::try_from(msg_line[..bash_byte].width()).expect("fits u16");
    assert_eq!(buf[(allow_x, msg_y)].style().fg, title_style.fg);
    assert_eq!(buf[(bash_x, msg_y)].style().fg, code_style.fg);
    assert_eq!(buf[(bash_x, msg_y)].style().bg, code_style.bg);

    let narrow_screen = render_to_string(&app, 42, 16);
    let narrow_lines: Vec<&str> = narrow_screen.lines().collect();
    let first_msg_row = narrow_lines
        .iter()
        .position(|line| line.contains("Allow bash"))
        .expect("first wrapped confirm message row");
    assert!(
        narrow_lines[first_msg_row + 1..]
            .iter()
            .any(|line| line.contains("tui_previews?")),
        "expected wrapped tail on a subsequent row:\n{narrow_screen}"
    );
    assert!(narrow_screen.contains("[Yes]"));
    assert!(narrow_screen.contains("[No]"));
}

#[test]
fn render_select_overlay_slides_window_past_visible_limit() {
    let mut app = App::new("gemini-4-hydrogen");
    let items: Vec<String> = (0..10).map(|i| format!("option-{i}")).collect();
    app.open_overlay(Overlay::select("Pick", items));

    for _ in 0..7 {
        app.handle_key(key(KeyCode::Down));
    }

    assert_snapshot!(render_snapshot(&app, 90, 20));
}

#[test]
fn render_palette_overlay_and_markdown_help_entry() {
    let mut app = App::new("gemini-4-hydrogen");
    type_text(&mut app, "/help");
    app.handle_key(key(KeyCode::Enter));

    let help_rendered = render_to_string(&app, 90, 70);
    assert!(help_rendered.contains("Slash Commands"));
    assert!(help_rendered.contains("Keybindings"));

    app.open_palette();
    let default_screen = render_snapshot(&app, 90, 24);

    type_text(&mut app, "zzzz-no-match");
    let empty_filter = render_snapshot(&app, 90, 24);

    assert_snapshot!(render_snapshot_matrix([
        ("default", default_screen),
        ("empty_filter", empty_filter),
    ]));
}

#[test]
fn render_overlay_and_completion_align_description_column() {
    struct AlignCase {
        name: &'static str,
        setup: fn(&mut App),
        selected_prefix: &'static str,
        unselected_prefix: &'static str,
    }

    let cases = [
        AlignCase {
            name: "palette",
            setup: App::open_palette,
            selected_prefix: "│ >  ",
            unselected_prefix: "│    ",
        },
        AlignCase {
            name: "completion",
            setup: |app| {
                app.handle_key(key(KeyCode::Char('/')));
            },
            selected_prefix: "> /",
            unselected_prefix: "  /",
        },
    ];

    for case in cases {
        let mut app = App::new("gemini-4-hydrogen");
        (case.setup)(&mut app);

        let rendered = render_to_string(&app, 100, 24);
        let entry_lines: Vec<&str> = rendered
            .lines()
            .filter(|line| {
                line.contains(case.selected_prefix) || line.contains(case.unselected_prefix)
            })
            .collect();
        assert!(
            entry_lines.len() >= 2,
            "{}: expected multiple rows, got:\n{rendered}",
            case.name
        );

        let desc_cols: Vec<usize> = entry_lines
            .iter()
            .map(|line| {
                let after_prefix = line
                    .split_once(case.selected_prefix)
                    .or_else(|| line.split_once(case.unselected_prefix))
                    .expect("row prefix")
                    .1;
                let gap = after_prefix.find("  ").expect("gap before description");
                let rest = &after_prefix[gap..];
                let desc_offset = rest
                    .find(|ch: char| ch != ' ')
                    .expect("non-space description start");
                gap + desc_offset
            })
            .collect();
        assert!(
            desc_cols.windows(2).all(|pair| pair[0] == pair[1]),
            "{}: descriptions should start at the same column, got {desc_cols:?} in:\n{rendered}",
            case.name
        );
    }
}

#[test]
fn render_completion_popup_formats_source_tags_and_nerd_icons() {
    struct SourceTagCase {
        name: &'static str,
        nerd: bool,
        prefix: char,
        candidates: Vec<TriggerCandidate>,
    }

    let mut past_window: Vec<TriggerCandidate> = (0..8)
        .map(|i| {
            candidate(
                &format!("/cmd-{i}"),
                &format!("/cmd-{i}"),
                &format!("Command {i}"),
                "[cmd]",
            )
        })
        .collect();
    past_window.push(candidate(
        "/review",
        "/review",
        "Code review skill",
        "[skill]",
    ));

    let cases = [
        SourceTagCase {
            name: "homogeneous_tags",
            nerd: false,
            prefix: '@',
            candidates: vec![
                candidate("src/main.rs", "@src/main.rs", "Entry point", "[file]"),
                candidate("src/lib.rs", "@src/lib.rs", "Library root", "[file]"),
            ],
        },
        SourceTagCase {
            name: "distinct_tag_past_window",
            nerd: false,
            prefix: '/',
            candidates: past_window,
        },
        SourceTagCase {
            name: "nerd_icons",
            nerd: true,
            prefix: '/',
            candidates: vec![
                candidate("/help", "/help", "Show help", "[cmd]"),
                candidate("/review", "/review", "Code review skill", "[skill]"),
            ],
        },
    ];

    let sections = cases.into_iter().map(|case| {
        let mut cfg = TuiConfig::default();
        if case.nerd {
            cfg.glyphs.search = "\u{f002}".to_owned();
        }
        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
        app.set_active_trigger(Some(ActiveTrigger {
            prefix: case.prefix,
            start_byte: 0,
            end_byte: 1,
            query: String::new(),
            candidates: case.candidates,
            selected: 0,
        }));

        (case.name, render_snapshot(&app, 100, 24))
    });

    assert_snapshot!(render_snapshot_matrix(sections));
}

#[test]
fn render_completion_popup_highlights_selected_row_source_tag() {
    let mut app = App::new("gemini-4-hydrogen");
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '/',
        start_byte: 0,
        end_byte: 1,
        query: String::new(),
        candidates: vec![
            candidate("/help", "/help", "Show help", "[cmd]"),
            candidate("/review", "/review", "Code review skill", "[skill]"),
        ],
        selected: 0,
    }));

    let buf = render_buffer(&app, 100, 24);
    let selected_style = app.theme().overlay.selected;
    let muted_style = app.theme().chrome.muted;

    let selected_y = (0..buf.area.height)
        .find(|&y| row_text(&buf, y).contains("> [cmd]"))
        .expect("selected completion row");
    let selected_line = row_text(&buf, selected_y);
    let tag = "[cmd]";
    let tag_x = u16::try_from(selected_line.find(tag).expect("source tag on selected row"))
        .expect("column fits in u16");
    let tag_len = u16::try_from(tag.len()).expect("tag length fits in u16");
    for offset in 0..tag_len {
        let cell_style = buf[(tag_x + offset, selected_y)].style();
        assert_eq!(
            cell_style.fg, selected_style.fg,
            "selected row source_tag fg at offset {offset} should match overlay.selected"
        );
        assert_eq!(
            cell_style.bg, selected_style.bg,
            "selected row source_tag bg at offset {offset} should match overlay.selected"
        );
        assert_eq!(
            cell_style.add_modifier, selected_style.add_modifier,
            "selected row source_tag modifiers at offset {offset} should match overlay.selected"
        );
    }

    let unselected_y = (0..buf.area.height)
        .find(|&y| {
            let line = row_text(&buf, y);
            line.contains("  [skill]") && !line.contains("> [skill]")
        })
        .expect("unselected completion row");
    let unselected_line = row_text(&buf, unselected_y);
    let unselected_tag_x = u16::try_from(
        unselected_line
            .find("[skill]")
            .expect("source tag on unselected row"),
    )
    .expect("column fits in u16");
    let unselected_cell_style = buf[(unselected_tag_x, unselected_y)].style();
    assert_eq!(
        unselected_cell_style.fg, muted_style.fg,
        "unselected row source_tag fg should match chrome.muted"
    );
    assert_ne!(
        unselected_cell_style.bg, selected_style.bg,
        "unselected row source_tag should not use overlay.selected bg"
    );
}

#[test]
fn render_overlays_align_search_query_with_list_items_across_presets() {
    for (preset, expected_prefix) in [("default", "⌕  "), ("nerd", "\u{f002}  "), ("ascii", "? ")]
    {
        let patch = load_builtin_tui_preset(preset).expect("built-in preset");
        let cfg = resolve_tui_config(None, Some(&patch), &TuiConfigPatch::default());

        let mut select_app = App::new("gemini-4-hydrogen").with_tui_config(cfg.clone());
        select_app.open_overlay(Overlay::select(
            "Model",
            vec!["alpha-model".into(), "beta-model".into()],
        ));
        let select_buf = render_buffer(&select_app, 90, 16);
        let query_row = (0..select_buf.area.height)
            .find_map(|y| {
                let row = row_text(&select_buf, y);
                row.contains("Type to filter...").then_some(row)
            })
            .expect("select search row");
        assert!(
            query_row.contains(&format!("{expected_prefix}Type to filter...")),
            "{preset}: expected {expected_prefix:?} before placeholder in `{query_row}`"
        );
        let item_row = (0..select_buf.area.height)
            .find_map(|y| {
                let row = row_text(&select_buf, y);
                row.contains("alpha-model").then_some(row)
            })
            .expect("select item row");
        let query_col = query_row[..query_row.find("Type to filter...").expect("query")].width();
        let item_col = item_row[..item_row.find("alpha-model").expect("item")].width();
        assert_eq!(
            query_col, item_col,
            "{preset}: select query col ({query_col}) should match item col ({item_col})\n{query_row}\n{item_row}"
        );

        let mut palette_app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
        palette_app.open_palette();
        let palette_buf = render_buffer(&palette_app, 90, 24);
        let (palette_query_y, palette_query_row) = (0..palette_buf.area.height)
            .find_map(|y| {
                let row = row_text(&palette_buf, y);
                row.contains("Type to filter...").then_some((y, row))
            })
            .expect("palette search row");
        let palette_item_row = row_text(&palette_buf, palette_query_y + 2);
        let palette_query_col = palette_query_row
            [..palette_query_row.find("Type to filter...").expect("query")]
            .width();
        let after_marker = palette_item_row.find('>').expect("palette selected marker") + 1;
        let item_start = after_marker
            + palette_item_row[after_marker..]
                .find(|ch: char| ch != ' ')
                .expect("palette item text");
        let palette_item_col = palette_item_row[..item_start].width();
        assert_eq!(
            palette_query_col, palette_item_col,
            "{preset}: palette query col ({palette_query_col}) should match item col ({palette_item_col})\n{palette_query_row}\n{palette_item_row}"
        );
    }
}

#[test]
fn render_completion_popup_renders_top_divider_above_candidates() {
    for (preset, divider) in [("default", "────"), ("ascii", "----")] {
        let patch = load_builtin_tui_preset(preset).expect("built-in preset");
        let cfg = resolve_tui_config(None, Some(&patch), &TuiConfigPatch::default());
        let mut app = App::new("gemini-4-hydrogen").with_tui_config(cfg);
        type_text(&mut app, "/he");

        let buf = render_buffer(&app, 90, 24);
        let item_y = (0..buf.area.height)
            .find(|&y| row_text(&buf, y).contains("> /help"))
            .expect("completion row");
        assert!(
            item_y > 0,
            "{preset}: completion row must leave room for top divider"
        );
        let divider_row = row_text(&buf, item_y - 1);
        assert!(
            divider_row.contains(divider),
            "{preset}: expected top divider `{divider}` directly above completion row, got `{divider_row}`"
        );
    }
}

#[test]
fn render_completion_popup_and_shell_transcript_entry() {
    let mut app = App::new("gemini-4-hydrogen");
    app.record_shell_result("echo hi".into(), "hi".into(), Some(0), true);
    app.record_shell_result("false".into(), "boom".into(), Some(1), false);

    type_text(&mut app, "/he");

    assert_snapshot!(render_snapshot(&app, 90, 24));
}
