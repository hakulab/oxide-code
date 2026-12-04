use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use ox_core::config::{KeyBindingValue, KeybindingsConfig};

use super::{CommandId, KeyChord, KeyMatch, KeySequence, Keymap, KeymapError};

#[test]
fn default_keymap_maps_core_bindings_and_reserves_esc() {
    let keymap = Keymap::default();

    assert_eq!(
        keymap.resolve(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Some(CommandId::Quit)
    );
    assert_eq!(
        keymap.resolve(&KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        Some(CommandId::QuitIfEmpty)
    );
    assert_eq!(
        keymap.resolve(&KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL)),
        Some(CommandId::ClearScreen)
    );
    assert_eq!(
        keymap.resolve(&KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)),
        Some(CommandId::ToggleExpand)
    );
    assert_eq!(
        keymap.resolve(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        Some(CommandId::DismissOverlay)
    );
    assert_eq!(
        keymap.resolve(&KeyEvent::new(
            KeyCode::Char('P'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT
        )),
        Some(CommandId::OpenPalette)
    );
    assert_eq!(
        keymap.resolve(&KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)),
        Some(CommandId::SteerInterrupt)
    );
    assert_eq!(
        keymap.resolve(&KeyEvent::new(
            KeyCode::Char('p'),
            KeyModifiers::SUPER | KeyModifiers::SHIFT
        )),
        Some(CommandId::OpenPalette)
    );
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

    for removed in [
        KeyChord::ctrl('b'),
        KeyChord::ctrl('f'),
        KeyChord::ctrl('h'),
        KeyChord::alt('b'),
        KeyChord::alt('f'),
        KeyChord::alt('d'),
    ] {
        assert_eq!(
            keymap.resolve(&KeyEvent::new(removed.code, removed.modifiers)),
            None,
            "expected {removed:?} to be unbound"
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
    let format_chords = |cmd| -> Vec<String> {
        keymap
            .chords_for(cmd)
            .into_iter()
            .map(|c| c.to_string())
            .collect()
    };

    assert_eq!(
        format_chords(CommandId::MoveWordLeft),
        ["Ctrl+Left", "Alt+Left"]
    );
    assert_eq!(
        format_chords(CommandId::MoveWordRight),
        ["Ctrl+Right", "Alt+Right"]
    );
    assert_eq!(
        format_chords(CommandId::MoveLineStart),
        ["Home", "Ctrl+A", "Cmd+Left"]
    );
    assert_eq!(
        format_chords(CommandId::MoveLineEnd),
        ["End", "Ctrl+E", "Cmd+Right"]
    );
    assert_eq!(
        format_chords(CommandId::MoveCursorHome),
        ["Ctrl+Home", "Cmd+Up"]
    );
    assert_eq!(
        format_chords(CommandId::MoveCursorEnd),
        ["Ctrl+End", "Cmd+Down"]
    );
    assert_eq!(
        format_chords(CommandId::KillWordLeft),
        ["Ctrl+Backspace", "Ctrl+W", "Alt+Backspace"]
    );
    assert_eq!(
        format_chords(CommandId::KillWordRight),
        ["Ctrl+Delete", "Alt+Delete"]
    );
    assert_eq!(
        format_chords(CommandId::KillToLineStart),
        ["Ctrl+U", "Cmd+Backspace"]
    );
    assert_eq!(
        format_chords(CommandId::InsertNewline),
        ["Shift+Enter", "Ctrl+J", "Alt+Enter"]
    );
    assert_eq!(
        format_chords(CommandId::OpenPalette),
        ["Ctrl+Shift+P", "Shift+Cmd+P"]
    );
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

    assert_eq!(
        keymap.resolve_sequence(&[]),
        KeyMatch::None,
        "empty prefix should not match"
    );
    assert_eq!(
        keymap.resolve_sequence(&[KeyChord::plain(KeyCode::Esc)]),
        KeyMatch::ExactAndPrefix(CommandId::DismissOverlay)
    );
    assert_eq!(
        keymap.resolve_sequence(&[KeyChord::plain(KeyCode::Esc), KeyChord::plain(KeyCode::Esc),]),
        KeyMatch::Exact(CommandId::OpenRewind)
    );
    assert_eq!(
        keymap.resolve_sequence(&[KeyChord::ctrl('x')]),
        KeyMatch::Prefix
    );
    assert_eq!(
        keymap.resolve_sequence(&[KeyChord::ctrl('x'), KeyChord::ctrl('e')]),
        KeyMatch::Exact(CommandId::OpenEditor)
    );
    assert_eq!(
        keymap.resolve_sequence(&[KeyChord::ctrl('g')]),
        KeyMatch::Exact(CommandId::OpenEditor)
    );
    assert_eq!(
        keymap.resolve_sequence(&[KeyChord::ctrl('x'), KeyChord::ctrl('a')]),
        KeyMatch::None
    );

    let editor_sequences: Vec<String> = keymap
        .sequences_for(CommandId::OpenEditor)
        .into_iter()
        .map(|seq| seq.to_string())
        .collect();
    assert_eq!(editor_sequences, ["Ctrl+G", "Ctrl+X Ctrl+E"]);

    let rewind_sequences: Vec<String> = keymap
        .sequences_for(CommandId::OpenRewind)
        .into_iter()
        .map(|seq| seq.to_string())
        .collect();
    assert_eq!(rewind_sequences, ["Esc Esc"]);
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
