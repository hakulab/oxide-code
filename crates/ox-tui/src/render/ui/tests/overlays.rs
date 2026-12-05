use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use super::super::render;
use crate::app::App;
use crate::input::overlay::Overlay;

use super::render_to_string;

#[test]
fn render_displays_inline_overlays_between_transcript_and_input() {
    let mut app = App::new("gemini-4-hydrogen");
    app.open_overlay(Overlay::select(
        "Model",
        vec!["gemini-4-hydrogen".into(), "gpt-6.2".into()],
    ));
    let select_screen = render_to_string(&app, 90, 16);
    assert!(select_screen.contains("Model (Enter select, Esc cancel)"));
    assert!(select_screen.contains("> gemini-4-hydrogen"));

    app.open_overlay(Overlay::confirm("Clear", "Discard history?"));
    let confirm_screen = render_to_string(&app, 90, 16);
    assert!(confirm_screen.contains("Discard history?"));
    assert!(confirm_screen.contains("[Yes]"));
    assert!(confirm_screen.contains("[No]"));

    app.open_overlay(Overlay::input("Tag"));
    let input_screen = render_to_string(&app, 90, 16);
    assert!(input_screen.contains("Tag (Enter confirm, Esc cancel)"));
}

#[test]
fn render_select_overlay_slides_window_past_visible_limit() {
    let mut app = App::new("gemini-4-hydrogen");
    let items: Vec<String> = (0..10).map(|i| format!("option-{i}")).collect();
    app.open_overlay(Overlay::select("Pick", items));

    for _ in 0..7 {
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }

    let screen = render_to_string(&app, 90, 16);
    assert!(screen.contains("> option-7"));
    assert!(!screen.contains("option-0"));
}

#[test]
fn render_palette_overlay_and_markdown_help_entry() {
    let mut app = App::new("gemini-4-hydrogen");
    for ch in "/help".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    let help_rendered = render_to_string(&app, 90, 70);
    assert!(help_rendered.contains("Slash Commands"));
    assert!(help_rendered.contains("Keybindings"));

    app.open_palette();
    let palette_rendered = render_to_string(&app, 90, 24);
    assert!(palette_rendered.contains("Command Palette"));
    assert!(palette_rendered.contains("⌕ Type to filter..."));
    assert!(palette_rendered.contains("────"));

    for ch in "zzzz-no-match".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let empty_rendered = render_to_string(&app, 90, 24);
    assert!(empty_rendered.contains("⌕ zzzz-no-match"));
    assert!(empty_rendered.contains("(no matching commands)"));
}

#[test]
fn render_palette_overlay_aligns_description_column() {
    let mut app = App::new("gemini-4-hydrogen");
    app.open_palette();
    let rendered = render_to_string(&app, 100, 24);
    let entry_lines: Vec<&str> = rendered
        .lines()
        .filter(|line| line.contains("│  ") || line.contains("│ > "))
        .collect();
    assert!(
        entry_lines.len() >= 2,
        "expected multiple palette rows, got:\n{rendered}"
    );

    let desc_cols: Vec<usize> = entry_lines
        .iter()
        .map(|line| {
            // Skip border ("│ "), selection prefix ("> " or "  "), then find the "  " before description.
            let after_prefix = line
                .split_once("│ > ")
                .or_else(|| line.split_once("│   "))
                .expect("palette row prefix")
                .1;
            let trimmed_start = after_prefix.find("  ").expect("gap before description");
            let rest = &after_prefix[trimmed_start..];
            let desc_offset = rest
                .find(|ch: char| ch != ' ')
                .expect("non-space description start");
            trimmed_start + desc_offset
        })
        .collect();
    assert!(
        desc_cols.windows(2).all(|pair| pair[0] == pair[1]),
        "palette descriptions should start at the same column, got {desc_cols:?} in:\n{rendered}"
    );
}

#[test]
fn render_completion_popup_aligns_description_column() {
    let mut app = App::new("gemini-4-hydrogen");
    app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
    let rendered = render_to_string(&app, 100, 24);
    let popup_lines: Vec<&str> = rendered
        .lines()
        .filter(|line| line.contains("[cmd]"))
        .collect();
    assert!(
        popup_lines.len() >= 2,
        "expected multiple completion rows, got:\n{rendered}"
    );

    let desc_cols: Vec<usize> = popup_lines
        .iter()
        .map(|line| {
            let after_tag = line.split_once("[cmd] ").expect("cmd tag").1;
            let gap = after_tag.find("  ").expect("gap before description");
            let rest = &after_tag[gap..];
            let desc_offset = rest
                .find(|ch: char| ch != ' ')
                .expect("non-space description start");
            gap + desc_offset
        })
        .collect();
    assert!(
        desc_cols.windows(2).all(|pair| pair[0] == pair[1]),
        "completion descriptions should start at the same column, got {desc_cols:?} in:\n{rendered}"
    );
}

#[test]
fn render_completion_popup_highlights_selected_row_source_tag() {
    let mut app = App::new("gemini-4-hydrogen");
    app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));

    let width = 100;
    let height = 24;
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| render(&app, frame))
        .expect("draw frame");
    let buf = terminal.backend().buffer();

    let selected_style = app.theme().overlay.selected;
    let muted_style = app.theme().chrome.muted;

    let row_text =
        |y: u16| -> String { (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>() };

    let selected_y = (0..height)
        .find(|&y| row_text(y).contains("> [cmd]"))
        .expect("selected completion row");
    let selected_line = row_text(selected_y);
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

    let unselected_y = (0..height)
        .find(|&y| {
            let line = row_text(y);
            line.contains("  [cmd]") && !line.contains("> [cmd]")
        })
        .expect("unselected completion row");
    let unselected_line = row_text(unselected_y);
    let unselected_tag_x = u16::try_from(
        unselected_line
            .find(tag)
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
fn render_completion_popup_and_shell_transcript_entry() {
    let mut app = App::new("gemini-4-hydrogen");
    app.record_shell_result("echo hi".into(), "hi".into(), Some(0), true);
    app.record_shell_result("false".into(), "boom".into(), Some(1), false);

    for ch in "/he".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }

    let rendered = render_to_string(&app, 90, 24);
    assert!(rendered.contains("[shell] !echo hi (exit 0)"));
    assert!(rendered.contains("[shell:local] !false (exit 1)"));
    assert!(rendered.contains("[cmd] /help"));
}
