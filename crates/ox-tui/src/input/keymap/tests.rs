use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ox_core::config::{KeyBindingValue, KeybindingsConfig};

use super::{CommandId, KeyChord, KeyMatch, KeySequence, Keymap, KeymapError};

#[test]
fn default_keymap_maps_core_bindings_and_reserves_esc() {
    let keymap = Keymap::default();
    let expected = [
        (KeyCode::Char('c'), KeyModifiers::CONTROL, CommandId::Quit),
        (
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
            CommandId::QuitIfEmpty,
        ),
        (
            KeyCode::Char('l'),
            KeyModifiers::CONTROL,
            CommandId::ClearScreen,
        ),
        (
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
            CommandId::ToggleExpand,
        ),
        (KeyCode::Esc, KeyModifiers::NONE, CommandId::DismissOverlay),
        (
            KeyCode::Char('P'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            CommandId::OpenPalette,
        ),
        (
            KeyCode::Enter,
            KeyModifiers::CONTROL,
            CommandId::SteerInterrupt,
        ),
        (
            KeyCode::Char('p'),
            KeyModifiers::SUPER | KeyModifiers::SHIFT,
            CommandId::OpenPalette,
        ),
    ];

    for (code, modifiers, command) in expected {
        assert_eq!(
            keymap.resolve(&KeyEvent::new(code, modifiers)),
            Some(command),
            "expected ({code:?}, {modifiers:?}) -> {command:?}"
        );
    }
}

#[test]
fn bind_and_unbind_override_defaults() {
    let mut keymap = Keymap::default();
    let chord = KeyChord::ctrl('q');
    keymap.bind(chord, CommandId::Quit);
    assert_eq!(
        keymap.resolve(&KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        Some(CommandId::Quit)
    );

    keymap.unbind(&chord);
    assert_eq!(
        keymap.resolve(&KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        None
    );
}

#[test]
fn default_keymap_maps_modern_editing_history_and_editor_chords() {
    let keymap = Keymap::default();
    let expected = [
        (KeyChord::plain(KeyCode::Left), CommandId::MoveCursorLeft),
        (KeyChord::plain(KeyCode::Right), CommandId::MoveCursorRight),
        (
            KeyChord::new(KeyCode::Left, KeyModifiers::ALT),
            CommandId::MoveWordLeft,
        ),
        (
            KeyChord::new(KeyCode::Left, KeyModifiers::CONTROL),
            CommandId::MoveWordLeft,
        ),
        (
            KeyChord::new(KeyCode::Right, KeyModifiers::ALT),
            CommandId::MoveWordRight,
        ),
        (
            KeyChord::new(KeyCode::Right, KeyModifiers::CONTROL),
            CommandId::MoveWordRight,
        ),
        (KeyChord::plain(KeyCode::Home), CommandId::MoveLineStart),
        (
            KeyChord::new(KeyCode::Left, KeyModifiers::SUPER),
            CommandId::MoveLineStart,
        ),
        (KeyChord::ctrl('a'), CommandId::MoveLineStart),
        (KeyChord::plain(KeyCode::End), CommandId::MoveLineEnd),
        (
            KeyChord::new(KeyCode::Right, KeyModifiers::SUPER),
            CommandId::MoveLineEnd,
        ),
        (KeyChord::ctrl('e'), CommandId::MoveLineEnd),
        (
            KeyChord::new(KeyCode::Home, KeyModifiers::CONTROL),
            CommandId::MoveCursorHome,
        ),
        (
            KeyChord::new(KeyCode::Up, KeyModifiers::SUPER),
            CommandId::MoveCursorHome,
        ),
        (
            KeyChord::new(KeyCode::End, KeyModifiers::CONTROL),
            CommandId::MoveCursorEnd,
        ),
        (
            KeyChord::new(KeyCode::Down, KeyModifiers::SUPER),
            CommandId::MoveCursorEnd,
        ),
        (
            KeyChord::new(KeyCode::Backspace, KeyModifiers::ALT),
            CommandId::KillWordLeft,
        ),
        (
            KeyChord::new(KeyCode::Backspace, KeyModifiers::CONTROL),
            CommandId::KillWordLeft,
        ),
        (KeyChord::ctrl('w'), CommandId::KillWordLeft),
        (
            KeyChord::new(KeyCode::Delete, KeyModifiers::ALT),
            CommandId::KillWordRight,
        ),
        (
            KeyChord::new(KeyCode::Delete, KeyModifiers::CONTROL),
            CommandId::KillWordRight,
        ),
        (
            KeyChord::new(KeyCode::Backspace, KeyModifiers::SUPER),
            CommandId::KillToLineStart,
        ),
        (KeyChord::ctrl('u'), CommandId::KillToLineStart),
        (KeyChord::ctrl('k'), CommandId::KillToLineEnd),
        (KeyChord::ctrl('y'), CommandId::Yank),
        (KeyChord::ctrl('p'), CommandId::HistoryPrev),
        (KeyChord::ctrl('n'), CommandId::HistoryNext),
        (KeyChord::ctrl('r'), CommandId::ReverseSearch),
        (KeyChord::ctrl('j'), CommandId::InsertNewline),
        (KeyChord::ctrl('g'), CommandId::OpenEditor),
    ];

    for (chord, command) in expected {
        assert_eq!(
            keymap.resolve(&KeyEvent::new(chord.code, chord.modifiers)),
            Some(command),
            "expected {chord:?} -> {command:?}"
        );
    }
}

#[test]
fn default_keymap_maps_undo_redo_history_and_scroll_chords() {
    let keymap = Keymap::default();
    let expected = [
        (KeyChord::ctrl('_'), CommandId::Undo),
        (
            KeyChord::new(
                KeyCode::Char('-'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            CommandId::Undo,
        ),
        (KeyChord::alt('z'), CommandId::Undo),
        (
            KeyChord::new(KeyCode::Char('z'), KeyModifiers::SUPER),
            CommandId::Undo,
        ),
        (
            KeyChord::new(KeyCode::Char('Z'), KeyModifiers::ALT | KeyModifiers::SHIFT),
            CommandId::Redo,
        ),
        (
            KeyChord::new(KeyCode::Char('z'), KeyModifiers::ALT | KeyModifiers::SHIFT),
            CommandId::Redo,
        ),
        (
            KeyChord::new(
                KeyCode::Char('Z'),
                KeyModifiers::SUPER | KeyModifiers::SHIFT,
            ),
            CommandId::Redo,
        ),
        (
            KeyChord::new(
                KeyCode::Char('z'),
                KeyModifiers::SUPER | KeyModifiers::SHIFT,
            ),
            CommandId::Redo,
        ),
        (KeyChord::plain(KeyCode::Up), CommandId::HistoryPrev),
        (KeyChord::plain(KeyCode::Down), CommandId::HistoryNext),
        (
            KeyChord::new(KeyCode::Up, KeyModifiers::SHIFT),
            CommandId::ScrollUp,
        ),
        (
            KeyChord::new(KeyCode::Down, KeyModifiers::SHIFT),
            CommandId::ScrollDown,
        ),
    ];

    for (chord, command) in expected {
        assert_eq!(
            keymap.resolve(&KeyEvent::new(chord.code, chord.modifiers)),
            Some(command),
            "expected {chord:?} -> {command:?}"
        );
    }

    for removed in [
        KeyChord::alt('_'),
        KeyChord::new(KeyCode::Char('_'), KeyModifiers::ALT | KeyModifiers::SHIFT),
        KeyChord::new(KeyCode::Char('-'), KeyModifiers::ALT | KeyModifiers::SHIFT),
    ] {
        assert_eq!(
            keymap.resolve(&KeyEvent::new(removed.code, removed.modifiers)),
            None,
            "expected removed chord {removed:?} to be unbound"
        );
    }
}

#[test]
fn key_chord_parses_and_formats_canonically() {
    assert_eq!(KeyChord::ctrl('Q'), KeyChord::ctrl('q'));
    assert_eq!(KeyChord::alt('X'), KeyChord::alt('x'));

    let cases = [
        ("ctrl+q", KeyChord::ctrl('q'), "Ctrl+Q"),
        (
            "Control+Shift+P",
            KeyChord::new(
                KeyCode::Char('p'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            "Ctrl+Shift+P",
        ),
        (
            "cmd+shift+p",
            KeyChord::new(
                KeyCode::Char('p'),
                KeyModifiers::SUPER | KeyModifiers::SHIFT,
            ),
            "Shift+Cmd+P",
        ),
        (
            "opt+backspace",
            KeyChord::new(KeyCode::Backspace, KeyModifiers::ALT),
            "Alt+Backspace",
        ),
        (
            "meta+pageup",
            KeyChord::new(KeyCode::PageUp, KeyModifiers::ALT),
            "Alt+PageUp",
        ),
        (
            "Ctrl+Plus",
            KeyChord::new(KeyCode::Char('+'), KeyModifiers::CONTROL),
            "Ctrl+Plus",
        ),
        (
            "cmd+plus",
            KeyChord::new(KeyCode::Char('+'), KeyModifiers::SUPER),
            "Cmd+Plus",
        ),
        ("plus", KeyChord::plain(KeyCode::Char('+')), "Plus"),
        ("space", KeyChord::plain(KeyCode::Char(' ')), "Space"),
        ("f12", KeyChord::plain(KeyCode::F(12)), "F12"),
        ("return", KeyChord::plain(KeyCode::Enter), "Enter"),
        ("escape", KeyChord::plain(KeyCode::Esc), "Esc"),
    ];

    for (raw, expected, formatted) in cases {
        let parsed: KeyChord = raw.parse().unwrap_or_else(|e| panic!("parse {raw}: {e}"));
        assert_eq!(parsed, expected, "input: {raw}");
        assert_eq!(parsed.to_string(), formatted, "display: {raw}");
        assert_eq!(
            formatted.parse::<KeyChord>().expect("roundtrip display"),
            expected
        );
    }
}

#[test]
fn key_chord_rejects_invalid_inputs() {
    for bad in [
        "",
        "   ",
        "Ctrl+",
        "Ctrl++",
        "+",
        "+a",
        "Hyper+a",
        "Ctrl+UnknownKey",
        "F13",
    ] {
        assert!(
            matches!(
                bad.parse::<KeyChord>(),
                Err(KeymapError::InvalidChord { .. })
            ),
            "expected {bad:?} to fail"
        );
    }
}

#[test]
fn command_id_all_roundtrips_names_and_descriptions() {
    for &cmd in CommandId::ALL {
        assert_eq!(CommandId::from_name(cmd.name()), Some(cmd));
        assert_ne!(cmd.description(), "");
    }
    assert_eq!(CommandId::from_name("does-not-exist"), None);
}

#[test]
fn from_config_overrides_unbinds_and_validates() {
    let mut config = KeybindingsConfig::new();
    config.insert("quit".into(), KeyBindingValue::Single("Ctrl+Q".into()));
    config.insert(
        "toggle-expand".into(),
        KeyBindingValue::Multiple(Vec::new()),
    );
    config.insert(
        "open-palette".into(),
        KeyBindingValue::Multiple(vec!["Ctrl+K".into(), "F1".into()]),
    );

    let keymap = Keymap::from_config(&config).expect("valid config");
    assert_eq!(
        keymap.resolve(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        None
    );
    assert_eq!(
        keymap.resolve(&KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)),
        Some(CommandId::Quit)
    );
    assert_eq!(keymap.chords_for(CommandId::ToggleExpand), []);
    assert_eq!(
        keymap.chords_for(CommandId::OpenPalette),
        vec![KeyChord::plain(KeyCode::F(1)), KeyChord::ctrl('k')]
    );

    let mut bad_action = KeybindingsConfig::new();
    bad_action.insert(
        "no-such-action".into(),
        KeyBindingValue::Single("Ctrl+X".into()),
    );
    assert_eq!(
        Keymap::from_config(&bad_action),
        Err(KeymapError::UnknownAction("no-such-action".into()))
    );
}

#[test]
fn chords_for_orders_plain_shift_ctrl_alt_cmd() {
    let keymap = Keymap::default();
    let cases: &[(CommandId, &[&str])] = &[
        (CommandId::MoveWordLeft, &["Ctrl+Left", "Alt+Left"]),
        (CommandId::MoveWordRight, &["Ctrl+Right", "Alt+Right"]),
        (CommandId::MoveLineStart, &["Home", "Ctrl+A", "Cmd+Left"]),
        (CommandId::MoveLineEnd, &["End", "Ctrl+E", "Cmd+Right"]),
        (CommandId::MoveCursorHome, &["Ctrl+Home", "Cmd+Up"]),
        (CommandId::MoveCursorEnd, &["Ctrl+End", "Cmd+Down"]),
        (
            CommandId::KillWordLeft,
            &["Ctrl+Backspace", "Ctrl+W", "Alt+Backspace"],
        ),
        (CommandId::KillWordRight, &["Ctrl+Delete", "Alt+Delete"]),
        (CommandId::KillToLineStart, &["Ctrl+U", "Cmd+Backspace"]),
        (
            CommandId::Undo,
            &["Ctrl+Shift+-", "Ctrl+_", "Alt+Z", "Cmd+Z"],
        ),
        (CommandId::Redo, &["Alt+Shift+Z", "Shift+Cmd+Z"]),
        (CommandId::HistoryPrev, &["Up", "Ctrl+P"]),
        (CommandId::HistoryNext, &["Down", "Ctrl+N"]),
        (CommandId::ScrollUp, &["Shift+Up"]),
        (CommandId::ScrollDown, &["Shift+Down"]),
        (
            CommandId::InsertNewline,
            &["Shift+Enter", "Ctrl+J", "Alt+Enter"],
        ),
        (CommandId::OpenPalette, &["Ctrl+Shift+P", "Shift+Cmd+P"]),
    ];

    for &(cmd, expected) in cases {
        let actual: Vec<String> = keymap
            .chords_for(cmd)
            .into_iter()
            .map(|c| c.to_string())
            .collect();
        assert_eq!(actual, expected, "chords_for({cmd:?})");
    }
}

#[test]
fn key_sequence_parses_formats_and_rejects_empty() {
    let single: KeySequence = "Ctrl+G".parse().expect("parse single chord");
    assert_eq!(single.len(), 1);
    assert!(!single.is_empty());
    assert_eq!(single.to_string(), "Ctrl+G");

    let seq: KeySequence = "  ctrl+x   ctrl+e  ".parse().expect("parse chord sequence");
    assert_eq!(
        seq,
        KeySequence::from_chords(vec![KeyChord::ctrl('x'), KeyChord::ctrl('e')])
    );
    assert_eq!(seq.len(), 2);
    assert_eq!(seq.to_string(), "Ctrl+X Ctrl+E");
    assert_eq!(
        seq.to_string()
            .parse::<KeySequence>()
            .expect("roundtrip display"),
        seq
    );

    let esc_esc: KeySequence = "esc esc".parse().expect("parse Esc Esc");
    assert_eq!(esc_esc.to_string(), "Esc Esc");

    for bad in ["", "   ", "Ctrl+X BadKey"] {
        assert!(
            matches!(
                bad.parse::<KeySequence>(),
                Err(KeymapError::InvalidChord { .. })
            ),
            "expected {bad:?} to fail"
        );
    }
}

#[test]
fn default_keymap_resolves_multi_key_sequences_and_prefixes() {
    let keymap = Keymap::default();
    let esc = KeyChord::plain(KeyCode::Esc);
    let cases: &[(&[KeyChord], KeyMatch)] = &[
        (&[], KeyMatch::None),
        (&[esc], KeyMatch::ExactAndPrefix(CommandId::DismissOverlay)),
        (&[esc, esc], KeyMatch::Exact(CommandId::OpenRewind)),
        (&[KeyChord::ctrl('x')], KeyMatch::Prefix),
        (
            &[KeyChord::ctrl('x'), KeyChord::ctrl('e')],
            KeyMatch::Exact(CommandId::OpenEditor),
        ),
        (
            &[KeyChord::ctrl('g')],
            KeyMatch::Exact(CommandId::OpenEditor),
        ),
        (&[KeyChord::ctrl('x'), KeyChord::ctrl('a')], KeyMatch::None),
    ];

    for (seq, expected) in cases {
        assert_eq!(keymap.resolve_sequence(seq), *expected, "seq: {seq:?}");
    }

    let format_sequences = |cmd| -> Vec<String> {
        keymap
            .sequences_for(cmd)
            .into_iter()
            .map(|seq| seq.to_string())
            .collect()
    };
    assert_eq!(
        format_sequences(CommandId::OpenEditor),
        ["Ctrl+G", "Ctrl+X Ctrl+E"]
    );
    assert_eq!(format_sequences(CommandId::OpenRewind), ["Esc Esc"]);
}

#[test]
fn from_config_supports_multi_key_sequences() {
    let mut config = KeybindingsConfig::new();
    config.insert(
        "open-rewind".into(),
        KeyBindingValue::Single("Ctrl+X r".into()),
    );
    let keymap = Keymap::from_config(&config).expect("valid sequence override");
    assert_eq!(
        keymap.resolve_sequence(&[KeyChord::plain(KeyCode::Esc), KeyChord::plain(KeyCode::Esc),]),
        KeyMatch::None
    );
    assert_eq!(
        keymap.resolve_sequence(&[KeyChord::ctrl('x'), KeyChord::plain(KeyCode::Char('r'))]),
        KeyMatch::Exact(CommandId::OpenRewind)
    );
}
