use super::{MAX_UNDO_HISTORY, TextCursor, TextInput};

#[test]
fn basic_insert_move_and_delete_are_utf8_safe() {
    let mut input = TextInput::default();
    input.insert_str("aé🦀b");
    assert_eq!(input.as_str(), "aé🦀b");
    assert_eq!(input.cursor(), "aé🦀b".len());

    input.move_left();
    input.move_left();
    input.backspace();
    assert_eq!(input.as_str(), "a🦀b");

    input.delete();
    assert_eq!(input.as_str(), "ab");

    input.move_home();
    input.move_right();
    input.insert_char('X');
    assert_eq!(input.as_str(), "aXb");

    input.move_end();
    assert_eq!(input.cursor(), 3);
}

#[test]
fn line_and_word_navigation_handles_multiline_text() {
    let mut input = TextInput::default();
    input.set_text("hello world\nfoo_bar baz".into());
    input.move_line_start();
    assert_eq!(input.cursor(), "hello world\n".len());

    input.move_word_right();
    assert_eq!(input.cursor(), "hello world\nfoo_bar".len());

    input.move_line_end();
    assert_eq!(input.cursor(), input.as_str().len());

    input.move_word_left();
    assert_eq!(input.cursor(), "hello world\nfoo_bar ".len());
}

#[test]
fn kill_and_yank_operations_update_kill_buffer() {
    let mut input = TextInput::default();
    input.set_text("one two\nthree".into());
    input.move_home();
    input.move_word_right();
    input.kill_to_line_end();
    assert_eq!(input.as_str(), "one\nthree");
    assert_eq!(input.kill_buffer(), " two");

    input.kill_to_line_end();
    assert_eq!(input.as_str(), "onethree");
    assert_eq!(input.kill_buffer(), "\n");

    input.move_end();
    input.kill_word_left();
    assert_eq!(input.as_str(), "");
    assert_eq!(input.kill_buffer(), "onethree");

    input.yank();
    assert_eq!(input.as_str(), "onethree");

    input.move_home();
    input.kill_word_right();
    assert_eq!(input.as_str(), "");
    assert_eq!(input.kill_buffer(), "onethree");

    input.insert_str("abc def");
    input.kill_to_line_start();
    assert_eq!(input.as_str(), "");
    assert_eq!(input.kill_buffer(), "abc def");
}

#[test]
fn text_cursor_without_kill_buffer_edits_in_place() {
    let mut value = "hello world".to_owned();
    let mut cursor = value.len();
    let mut editor = TextCursor::new(&mut value, &mut cursor);
    editor.kill_word_left();
    editor.yank();
    assert_eq!(value, "hello ");
    assert_eq!(cursor, 6);
}

#[test]
fn multiline_line_start_end_differs_from_buffer_home_end() {
    let mut input = TextInput::default();
    input.set_text("first\nsecond line\nthird".into());

    input.move_home();
    for _ in 0..9 {
        input.move_right();
    }
    assert_eq!(input.cursor(), "first\nsec".len());

    input.move_line_start();
    assert_eq!(input.cursor(), "first\n".len());
    input.move_line_end();
    assert_eq!(input.cursor(), "first\nsecond line".len());

    input.move_home();
    assert_eq!(input.cursor(), 0);
    input.move_end();
    assert_eq!(input.cursor(), input.as_str().len());
}

#[test]
fn utf8_multibyte_chars_work_across_move_word_delete_kill_and_yank() {
    let mut input = TextInput::default();
    input.set_text("café 中文 🦀🚀 end".into());

    input.move_word_left();
    assert_eq!(input.cursor(), "café 中文 🦀🚀 ".len());
    input.move_word_left();
    assert_eq!(input.cursor(), "café ".len());
    input.move_word_left();
    assert_eq!(input.cursor(), 0);

    input.move_word_right();
    assert_eq!(input.cursor(), "café".len());
    input.move_word_right();
    assert_eq!(input.cursor(), "café 中文".len());

    input.backspace();
    assert_eq!(input.as_str(), "café 中 🦀🚀 end");
    input.move_right();
    input.delete();
    assert_eq!(input.as_str(), "café 中 🚀 end");

    input.kill_word_right();
    assert_eq!(input.as_str(), "café 中 ");
    assert_eq!(input.kill_buffer(), "🚀 end");
    input.yank();
    assert_eq!(input.as_str(), "café 中 🚀 end");

    input.move_line_start();
    input.move_word_right();
    input.kill_to_line_start();
    assert_eq!(input.as_str(), " 中 🚀 end");
    assert_eq!(input.kill_buffer(), "café");
    input.yank();
    assert_eq!(input.as_str(), "café 中 🚀 end");

    input.set_text("  🦀".into());
    input.kill_word_left();
    assert_eq!(input.as_str(), "");
    assert_eq!(input.kill_buffer(), "  🦀");
}

#[test]
fn kill_and_delete_edge_cases_at_boundaries_are_no_ops() {
    let mut input = TextInput::default();
    input.set_text("a_one\n_two".into());

    input.move_home();
    input.move_right();
    input.kill_to_line_end();
    assert_eq!(input.as_str(), "a\n_two");
    assert_eq!(input.kill_buffer(), "_one");

    input.kill_to_line_end();
    assert_eq!(input.as_str(), "a_two");
    assert_eq!(input.kill_buffer(), "\n");

    input.move_end();
    input.kill_to_line_end();
    input.delete();
    input.kill_word_right();
    assert_eq!(input.as_str(), "a_two");
    assert_eq!(input.kill_buffer(), "\n");

    input.move_home();
    input.backspace();
    input.kill_to_line_start();
    input.kill_word_left();
    assert_eq!(input.as_str(), "a_two");
    assert_eq!(input.kill_buffer(), "\n");

    let mut fresh = TextInput::default();
    fresh.yank();
    assert_eq!(fresh.as_str(), "");
}

#[test]
fn move_up_and_move_down_navigate_multiline_lines_and_preserve_column() {
    let mut input = TextInput::default();
    assert!(!input.move_up());
    assert!(!input.move_down());

    input.set_text("single line".into());
    assert!(!input.move_up());
    assert!(!input.move_down());

    input.set_text("café line\nhi\n中文🚀 end\n".into());
    assert!(!input.move_down());
    assert!(input.move_up());
    assert_eq!(input.cursor(), "café line\nhi\n".len());

    for _ in 0..3 {
        input.move_right();
    }
    assert_eq!(input.cursor(), "café line\nhi\n中文🚀".len());

    assert!(input.move_up());
    assert_eq!(input.cursor(), "café line\nhi".len());

    assert!(input.move_up());
    assert_eq!(input.cursor(), "ca".len());
    assert!(!input.move_up());

    assert!(input.move_down());
    assert_eq!(input.cursor(), "café line\nhi".len());
    assert!(input.move_down());
    assert_eq!(input.cursor(), "café line\nhi\n中文".len());
    assert!(input.move_down());
    assert_eq!(input.cursor(), input.as_str().len());
    assert!(!input.move_down());
}

#[test]
fn undo_and_redo_roundtrip_word_coalescing_and_edit_invalidation() {
    let mut input = TextInput::default();
    assert!(!input.undo());
    assert!(!input.redo());

    for ch in "hello world".chars() {
        input.insert_char(ch);
    }
    assert_eq!(input.as_str(), "hello world");

    assert!(input.undo());
    assert_eq!(input.as_str(), "hello ");
    assert_eq!(input.cursor(), 6);

    assert!(input.undo());
    assert_eq!(input.as_str(), "hello");
    assert_eq!(input.cursor(), 5);

    assert!(input.undo());
    assert_eq!(input.as_str(), "");
    assert_eq!(input.cursor(), 0);
    assert!(!input.undo());

    assert!(input.redo());
    assert_eq!(input.as_str(), "hello");
    assert!(input.redo());
    assert_eq!(input.as_str(), "hello ");
    assert!(input.redo());
    assert_eq!(input.as_str(), "hello world");
    assert_eq!(input.cursor(), 11);
    assert!(!input.redo());

    input.move_word_left();
    input.insert_char('2');
    assert_eq!(input.as_str(), "hello 2world");
    assert!(input.undo());
    assert_eq!(input.as_str(), "hello world");
    assert_eq!(input.cursor(), 6);

    input.insert_char('!');
    assert_eq!(input.as_str(), "hello !world");
    assert!(!input.redo());
}

#[test]
fn undo_covers_destructive_edits_kill_yank_replace_clear_and_noops() {
    let mut input = TextInput::default();
    input.insert_str("one two\ncats");
    assert_eq!(input.as_str(), "one two\ncats");

    input.backspace();
    assert_eq!(input.as_str(), "one two\ncat");
    input.move_home();
    input.delete();
    assert_eq!(input.as_str(), "ne two\ncat");
    input.kill_word_right();
    assert_eq!(input.as_str(), " two\ncat");
    input.kill_to_line_end();
    assert_eq!(input.as_str(), "\ncat");
    input.yank();
    assert_eq!(input.as_str(), " two\ncat");
    input.move_end();
    input.kill_word_left();
    assert_eq!(input.as_str(), " two\n");
    input.kill_to_line_start();
    assert_eq!(input.as_str(), " two\n");
    input.replace_range(1, 4, "SIX");
    assert_eq!(input.as_str(), " SIX\n");
    input.clear();
    assert_eq!(input.as_str(), "");
    input.clear();

    let expected = [
        " SIX\n",
        " two\n",
        " two\ncat",
        "\ncat",
        " two\ncat",
        "ne two\ncat",
        "one two\ncat",
        "one two\ncats",
        "",
    ];
    for state in expected {
        assert!(input.undo(), "expected undo to restore {state:?}");
        assert_eq!(input.as_str(), state);
    }
    assert!(!input.undo());

    input.backspace();
    input.kill_to_line_start();
    input.kill_word_left();
    input.insert_str("");
    assert!(input.redo());
    assert_eq!(input.as_str(), "one two\ncats");
}

#[test]
fn undo_history_is_bounded_and_cleared_on_set_and_take_text() {
    let mut input = TextInput::default();
    for i in 0..120 {
        input.insert_str(&format!("{i} "));
    }
    let mut undone = 0;
    while input.undo() {
        undone += 1;
    }
    assert_eq!(undone, MAX_UNDO_HISTORY);

    input.set_text("reset".into());
    assert!(!input.undo());
    assert!(!input.redo());

    input.insert_char('!');
    assert_eq!(input.take_text(), "reset!");
    assert!(!input.undo());
    assert!(!input.redo());
}
