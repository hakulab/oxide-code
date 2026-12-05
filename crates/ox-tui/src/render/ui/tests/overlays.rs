use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use unicode_width::UnicodeWidthStr as _;

use super::super::render;
use super::render_to_string;
use crate::app::App;
use crate::input::overlay::Overlay;
use crate::input::trigger::{ActiveTrigger, TriggerCandidate};
use crate::style::config::TuiConfig;

#[test]
fn render_displays_inline_overlays_between_transcript_and_input() {
    let mut app = App::new("gemini-4-hydrogen");
    app.open_overlay(Overlay::select(
        "Model",
        vec!["gemini-4-hydrogen".into(), "gpt-6.2".into()],
    ));
    let select_screen = render_to_string(&app, 90, 16);
    assert!(select_screen.contains("Model (Enter select, Esc cancel)"));
    assert!(select_screen.contains("⌕ Type to filter..."));
    assert!(select_screen.contains("────"));
    assert!(select_screen.contains("> gemini-4-hydrogen"));

    for ch in "gpt".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let filtered_select = render_to_string(&app, 90, 16);
    assert!(filtered_select.contains("⌕ gpt"));
    assert!(filtered_select.contains("> gpt-6.2"));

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
fn render_confirm_overlay_renders_markdown_inline_code_and_wraps() {
    let mut app = App::new("gemini-4-hydrogen");
    app.open_overlay(Overlay::confirm(
        "Approve tool execution",
        "Allow `bash` to run `cargo test -p ox-tui --test tui_previews`?",
    ));

    let width = 90;
    let height = 16;
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|frame| render(&app, frame))
        .expect("draw frame");
    let buf = terminal.backend().buffer();
    let row_text =
        |y: u16| -> String { (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>() };

    let msg_y = (0..height)
        .find(|&y| row_text(y).contains("Allow bash to run"))
        .expect("rendered confirm message row");
    let msg_line = row_text(msg_y);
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
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }

    let screen = render_to_string(&app, 90, 20);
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
        .filter(|line| line.contains("│    ") || line.contains("│  > "))
        .collect();
    assert!(
        entry_lines.len() >= 2,
        "expected multiple palette rows, got:\n{rendered}"
    );

    let desc_cols: Vec<usize> = entry_lines
        .iter()
        .map(|line| {
            let after_prefix = line
                .split_once("│  > ")
                .or_else(|| line.split_once("│    "))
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
        .filter(|line| line.contains("> /") || line.contains("  /"))
        .collect();
    assert!(
        popup_lines.len() >= 2,
        "expected multiple completion rows, got:\n{rendered}"
    );

    let desc_cols: Vec<usize> = popup_lines
        .iter()
        .map(|line| {
            let after_prefix = line
                .split_once("> /")
                .or_else(|| line.split_once("  /"))
                .expect("completion row prefix")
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
        "completion descriptions should start at the same column, got {desc_cols:?} in:\n{rendered}"
    );
}

#[test]
fn render_completion_popup_hides_homogeneous_source_tags() {
    let mut app = App::new("gemini-4-hydrogen");
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '@',
        start_byte: 0,
        end_byte: 1,
        query: String::new(),
        candidates: vec![
            TriggerCandidate {
                label: "src/main.rs".to_owned(),
                insert_text: "@src/main.rs".to_owned(),
                description: "Entry point".to_owned(),
                source_tag: "[file]",
            },
            TriggerCandidate {
                label: "src/lib.rs".to_owned(),
                insert_text: "@src/lib.rs".to_owned(),
                description: "Library root".to_owned(),
                source_tag: "[file]",
            },
        ],
        selected: 0,
    }));

    let rendered = render_to_string(&app, 100, 24);
    assert!(rendered.contains("> @src/main.rs"));
    assert!(rendered.contains("  @src/lib.rs"));
    assert!(
        !rendered.contains("[file]"),
        "homogeneous [file] tags should be hidden:\n{rendered}"
    );
}

#[test]
fn render_completion_popup_shows_source_tags_when_distinct_tag_is_past_visible_window() {
    let mut app = App::new("gemini-4-hydrogen");
    let mut candidates: Vec<TriggerCandidate> = (0..8)
        .map(|i| TriggerCandidate {
            label: format!("/cmd-{i}"),
            insert_text: format!("/cmd-{i}"),
            description: format!("Command {i}"),
            source_tag: "[cmd]",
        })
        .collect();
    candidates.push(TriggerCandidate {
        label: "/review".to_owned(),
        insert_text: "/review".to_owned(),
        description: "Code review skill".to_owned(),
        source_tag: "[skill]",
    });
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '/',
        start_byte: 0,
        end_byte: 1,
        query: String::new(),
        candidates,
        selected: 0,
    }));

    let rendered = render_to_string(&app, 100, 24);
    assert!(
        rendered.contains("> [cmd] /cmd-0"),
        "source_tag column should remain visible when a distinct tag lies past MAX_COMPLETION_ROWS:\n{rendered}"
    );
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
            TriggerCandidate {
                label: "/help".to_owned(),
                insert_text: "/help".to_owned(),
                description: "Show help".to_owned(),
                source_tag: "[cmd]",
            },
            TriggerCandidate {
                label: "/review".to_owned(),
                insert_text: "/review".to_owned(),
                description: "Code review skill".to_owned(),
                source_tag: "[skill]",
            },
        ],
        selected: 0,
    }));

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
            line.contains("  [skill]") && !line.contains("> [skill]")
        })
        .expect("unselected completion row");
    let unselected_line = row_text(unselected_y);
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
fn render_completion_popup_uses_nerd_icons_for_mixed_source_tags() {
    let mut tui_config = TuiConfig::default();
    tui_config.glyphs.search = "\u{f002}".to_owned();
    let mut app = App::new("gemini-4-hydrogen").with_tui_config(tui_config);
    app.set_active_trigger(Some(ActiveTrigger {
        prefix: '/',
        start_byte: 0,
        end_byte: 1,
        query: String::new(),
        candidates: vec![
            TriggerCandidate {
                label: "/help".to_owned(),
                insert_text: "/help".to_owned(),
                description: "Show help".to_owned(),
                source_tag: "[cmd]",
            },
            TriggerCandidate {
                label: "/review".to_owned(),
                insert_text: "/review".to_owned(),
                description: "Code review skill".to_owned(),
                source_tag: "[skill]",
            },
        ],
        selected: 0,
    }));

    let rendered = render_to_string(&app, 100, 24);
    assert!(rendered.contains("> \u{f120} /help"));
    assert!(rendered.contains("  \u{f0e7} /review"));
    assert!(!rendered.contains("[cmd]"));
    assert!(!rendered.contains("[skill]"));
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
    assert!(rendered.contains("> /help"));
    assert!(!rendered.contains("[cmd]"));
}
