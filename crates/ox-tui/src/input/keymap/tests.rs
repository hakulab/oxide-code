use crossterm::event::{KeyCode, KeyModifiers};

use super::config::KeyBindingValue;
use super::{CommandId, KeyChord, KeyMatch, KeySequence, KeybindingsConfig, Keymap, KeymapError};
use crate::test_support::{alt, ctrl};

#[test]
fn bind_and_unbind_override_defaults() {
    let mut keymap = Keymap::default();
    let chord = KeyChord::ctrl('q');
    keymap.bind(chord, CommandId::Quit);
    assert_eq!(keymap.resolve(&ctrl('q')), Some(CommandId::Quit));

    keymap.unbind(&chord);
    assert_eq!(keymap.resolve(&ctrl('q')), None);
}

#[test]
fn key_chord_parses_and_formats_canonically() {
    assert_eq!(KeyChord::ctrl('Q'), KeyChord::ctrl('q'));
    assert_eq!(KeyChord::alt('X'), KeyChord::alt('x'));
    assert_eq!(
        KeyChord::plain(KeyCode::Char('P')).with_ctrl().with_shift(),
        KeyChord::new(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )
    );
    assert_eq!(
        KeyChord::plain(KeyCode::Char('Z')).with_super().with_alt(),
        KeyChord::new(KeyCode::Char('z'), KeyModifiers::SUPER | KeyModifiers::ALT)
    );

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
            "Cmd+Shift+P",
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
        (
            "shift+insert",
            KeyChord::plain(KeyCode::Insert).with_shift(),
            "Shift+Insert",
        ),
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
fn toggle_mouse_capture_is_unbound_by_default_and_bindable_via_config() {
    let default_keymap = Keymap::default();
    assert_eq!(
        default_keymap.sequences_for(CommandId::ToggleMouseCapture),
        []
    );

    let mut config = KeybindingsConfig::new();
    config.insert(
        "toggle-mouse-capture".into(),
        KeyBindingValue::Single("Alt+Shift+M".into()),
    );

    let keymap = Keymap::from_config(&config).expect("valid mouse capture override");

    assert_eq!(
        keymap.chords_for(CommandId::ToggleMouseCapture),
        vec![KeyChord::alt('m').with_shift()]
    );
}

#[test]
fn clear_input_defaults_to_alt_u_and_supports_rebinding_and_unbinding() {
    let default_keymap = Keymap::default();

    assert_eq!(
        default_keymap.resolve(&alt('u')),
        Some(CommandId::ClearInput)
    );
    assert_eq!(
        default_keymap.chords_for(CommandId::ClearInput),
        vec![KeyChord::alt('u')]
    );

    let mut rebind_config = KeybindingsConfig::new();
    rebind_config.insert(
        "clear-input".into(),
        KeyBindingValue::Single("Ctrl+Shift+U".into()),
    );
    let rebound = Keymap::from_config(&rebind_config).expect("valid clear-input rebind");

    assert_eq!(rebound.resolve(&alt('u')), None);
    assert_eq!(
        rebound.chords_for(CommandId::ClearInput),
        vec![KeyChord::ctrl('u').with_shift()]
    );

    let mut unbind_config = KeybindingsConfig::new();
    unbind_config.insert("clear-input".into(), KeyBindingValue::Multiple(Vec::new()));
    let unbound = Keymap::from_config(&unbind_config).expect("valid clear-input unbind");

    assert_eq!(unbound.resolve(&alt('u')), None);
    assert_eq!(unbound.sequences_for(CommandId::ClearInput), []);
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
    assert_eq!(keymap.resolve(&ctrl('c')), Some(CommandId::Interrupt));
    assert_eq!(keymap.resolve(&ctrl('q')), Some(CommandId::Quit));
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
    let mut keymap = Keymap::default();
    for chord in [
        KeyChord::new(KeyCode::Char('q'), KeyModifiers::SUPER),
        KeyChord::alt('q'),
        KeyChord::ctrl('q'),
        KeyChord::plain(KeyCode::F(2)).with_shift(),
        KeyChord::plain(KeyCode::F(2)),
    ] {
        keymap.bind(chord, CommandId::Quit);
    }

    let actual: Vec<String> = keymap
        .chords_for(CommandId::Quit)
        .into_iter()
        .map(|c| c.to_string())
        .collect();
    assert_eq!(actual, ["F2", "Shift+F2", "Ctrl+Q", "Alt+Q", "Cmd+Q"]);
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
