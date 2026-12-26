use ox_core::plugin::PluginHint;
use tempfile::TempDir;

use super::{
    HINT_ID_CLEAR_INPUT, HINT_ID_COLLAPSED_TOOLS, HintContext, HintEngine, HintSpec, HintStore,
    HintTrigger, PLUGIN_HINT_MAX_CHARS, sanitize_plugin_hint_text,
};
use crate::input::keymap::{CommandId, KeySequence, Keymap};
use crate::style::config::{TuiHintsConfig, TuiTriggerConfig};

fn test_config() -> TuiHintsConfig {
    TuiHintsConfig {
        enabled: true,
        max_shows_per_hint: 2,
        cooldown_secs: 60,
        min_interval_secs: 10,
    }
}

fn ctx_at(now_ms: u64) -> HintContext {
    HintContext {
        now_ms,
        ..HintContext::default()
    }
}

#[test]
fn disabled_config_suppresses_all_hints() {
    let mut cfg = test_config();
    cfg.enabled = false;
    let mut engine = HintEngine::new(cfg);
    let ctx = HintContext {
        turn_count: 5,
        has_tool_error: true,
        has_collapsed_tools: true,
        has_long_input: true,
        now_ms: 100_000,
    };
    assert!(engine.evaluate(&ctx, None).is_none());
}

#[test]
fn priority_order_and_min_interval_are_enforced() {
    let mut engine = HintEngine::with_empty_catalog(test_config());
    engine.register(HintSpec {
        id: "low".to_owned(),
        text: "Low priority".to_owned(),
        priority: 1,
        trigger: HintTrigger::Always,
    });
    engine.register(HintSpec {
        id: "high".to_owned(),
        text: "High priority".to_owned(),
        priority: 10,
        trigger: HintTrigger::Always,
    });

    let first = engine
        .evaluate(&ctx_at(10_000), None)
        .expect("high-priority hint should activate");
    assert_eq!(first.id, "high");

    assert!(engine.dismiss_active(None));
    assert!(engine.active().is_none());

    assert!(engine.evaluate(&ctx_at(15_000), None).is_none());

    let second = engine
        .evaluate(&ctx_at(20_000), None)
        .expect("low-priority hint should activate after min_interval");
    assert_eq!(second.id, "low");
}

#[test]
fn cooldown_max_shows_and_persistence_round_trip() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("tui-hints.json");
    let mut store = HintStore::open(&path);
    let cfg = TuiHintsConfig {
        enabled: true,
        max_shows_per_hint: 2,
        cooldown_secs: 60,
        min_interval_secs: 0,
    };

    let mut engine = HintEngine::with_empty_catalog(cfg);
    engine.register(HintSpec {
        id: "tip.one".to_owned(),
        text: "Tip one".to_owned(),
        priority: 5,
        trigger: HintTrigger::OnCollapsedTools,
    });

    let collapsed_at = |now_ms| HintContext {
        has_collapsed_tools: true,
        now_ms,
        ..HintContext::default()
    };

    let shown = engine
        .evaluate(&collapsed_at(100_000), Some(&mut store))
        .expect("first show should succeed");
    assert_eq!(shown.id, "tip.one");
    assert!(path.exists(), "first write should persist tui-hints.json");

    let mut reopened_store = HintStore::open(&path);
    let mut reloaded = HintEngine::with_empty_catalog(cfg);
    reloaded.register(HintSpec {
        id: "tip.one".to_owned(),
        text: "Tip one".to_owned(),
        priority: 5,
        trigger: HintTrigger::OnCollapsedTools,
    });
    reloaded.load_from_store(&reopened_store);

    assert!(
        reloaded
            .evaluate(&collapsed_at(130_000), Some(&mut reopened_store))
            .is_none()
    );

    let second = reloaded
        .evaluate(&collapsed_at(160_000), Some(&mut reopened_store))
        .expect("second show should succeed after cooldown");
    assert_eq!(second.id, "tip.one");

    assert!(reloaded.dismiss_active(Some(&mut reopened_store)));
    let records = HintStore::open(&path).load();
    let rec = records.get("tip.one").expect("tip.one record");
    assert_eq!(rec.shown_count, 2);
    assert!(rec.dismissed);
}

#[test]
fn hint_store_recovers_from_corrupt_json_on_load_and_update() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("tui-hints.json");
    std::fs::write(&path, "{not valid json").expect("write corrupt hints file");

    let mut store = HintStore::open(&path);
    assert!(store.load().is_empty());

    store.update(|map| {
        map.entry("tip.recovered".to_owned()).or_default().dismissed = true;
    });

    let reloaded = HintStore::open(&path).load();
    assert!(
        reloaded
            .get("tip.recovered")
            .is_some_and(|record| record.dismissed)
    );
}

#[test]
fn dynamic_plugin_hint_takes_priority_and_respects_caps() {
    let mut engine = HintEngine::new(test_config());
    engine.push_dynamic("plugin.git", "Run /diff to review staged changes", 100);

    let active = engine
        .evaluate(
            &HintContext {
                turn_count: 5,
                has_collapsed_tools: true,
                now_ms: 50_000,
                ..HintContext::default()
            },
            None,
        )
        .expect("plugin hint should win on priority");
    assert_eq!(active.id, "plugin.git");
    assert_eq!(active.text, "Run /diff to review staged changes");
}

#[test]
fn zero_max_shows_clock_skew_and_disable_config_edge_cases() {
    let mut zero_cfg = test_config();
    zero_cfg.max_shows_per_hint = 0;
    let mut zero_engine = HintEngine::with_empty_catalog(zero_cfg);
    zero_engine.register(HintSpec {
        id: "zero".to_owned(),
        text: "Never shown".to_owned(),
        priority: 1,
        trigger: HintTrigger::Always,
    });
    assert!(zero_engine.evaluate(&ctx_at(100_000), None).is_none());

    let mut skew_engine = HintEngine::with_empty_catalog(test_config());
    skew_engine.register(HintSpec {
        id: "a".to_owned(),
        text: "Tip A".to_owned(),
        priority: 2,
        trigger: HintTrigger::Always,
    });
    skew_engine.register(HintSpec {
        id: "b".to_owned(),
        text: "Tip B".to_owned(),
        priority: 1,
        trigger: HintTrigger::Always,
    });
    assert!(skew_engine.evaluate(&ctx_at(50_000), None).is_some());
    assert!(skew_engine.dismiss_active(None));
    assert!(skew_engine.evaluate(&ctx_at(10_000), None).is_none());

    let mut toggle_engine = HintEngine::with_empty_catalog(test_config());
    toggle_engine.register(HintSpec {
        id: "active".to_owned(),
        text: "Active tip".to_owned(),
        priority: 1,
        trigger: HintTrigger::Always,
    });
    assert!(toggle_engine.evaluate(&ctx_at(10_000), None).is_some());
    let mut disabled = test_config();
    disabled.enabled = false;
    toggle_engine.set_config(disabled);
    assert!(toggle_engine.active().is_none());
}

#[test]
fn sanitize_plugin_hint_text_strips_ansi_control_whitespace_and_truncates() {
    let raw = concat!(
        "\x1b[31mRun\x1b[0m \x1b]0;window title\x07/diff\t\n",
        "\x1b]8;;https://example.com\x1b\\now\x00\x08  \x1bM please\x1b",
    );
    assert_eq!(
        sanitize_plugin_hint_text(raw).as_deref(),
        Some("Run /diff now please")
    );

    assert_eq!(sanitize_plugin_hint_text(" \x1b[32m\t\n\x00 "), None);

    let long = "a".repeat(PLUGIN_HINT_MAX_CHARS + 25);
    let sanitized = sanitize_plugin_hint_text(&long).expect("non-empty");
    assert_eq!(sanitized.chars().count(), PLUGIN_HINT_MAX_CHARS);
}

#[test]
fn plugin_hint_guardrails_validate_namespace_and_clamp_priority() {
    let mut engine = HintEngine::new(test_config());

    let valid_hint = PluginHint {
        id: "tip".to_owned(),
        text: "Use /git-diff".to_owned(),
        priority: 100,
    };
    assert!(engine.register_plugin_hint("   ", &valid_hint).is_err());
    assert!(
        engine
            .register_plugin_hint("bad\nname", &valid_hint)
            .is_err()
    );
    assert!(
        engine
            .register_plugin_hint(
                "git",
                &PluginHint {
                    id: "  ".to_owned(),
                    text: "Use /git-diff".to_owned(),
                    priority: 10,
                },
            )
            .is_err()
    );
    assert!(
        engine
            .push_plugin_hint(
                "git",
                &PluginHint {
                    id: "bad\x1bid".to_owned(),
                    text: "Use /git-diff".to_owned(),
                    priority: 10,
                },
            )
            .is_err()
    );
    assert!(
        engine
            .push_plugin_hint(
                "git",
                &PluginHint {
                    id: "empty".to_owned(),
                    text: "\x1b[31m   \n\t".to_owned(),
                    priority: 10,
                },
            )
            .is_err()
    );

    engine
        .push_plugin_hint(
            "git",
            &PluginHint {
                id: "diff".to_owned(),
                text: "\x1b[1mRun /diff\x1b[0m\nsoon".to_owned(),
                priority: 999,
            },
        )
        .expect("valid plugin hint");

    let builtin = engine
        .evaluate(
            &HintContext {
                has_collapsed_tools: true,
                now_ms: 10_000,
                ..HintContext::default()
            },
            None,
        )
        .expect("builtin collapsed_tools should beat clamped plugin hint");
    assert_eq!(builtin.id, HINT_ID_COLLAPSED_TOOLS);

    assert!(engine.dismiss_active(None));
    let plugin = engine
        .evaluate(
            &HintContext {
                has_collapsed_tools: true,
                now_ms: 25_000,
                ..HintContext::default()
            },
            None,
        )
        .expect("plugin hint should activate next");
    assert_eq!(plugin.id, "git:diff");
    assert_eq!(plugin.text, "Run /diff soon");
}

#[test]
fn plugin_hint_respects_enabled_max_shows_cooldown_and_single_slot() {
    let mut disabled = test_config();
    disabled.enabled = false;
    let mut disabled_engine = HintEngine::with_empty_catalog(disabled);
    assert!(
        disabled_engine
            .push_plugin_hint("git", &make_plugin_hint("diff", "Run /diff", 10))
            .is_err()
    );

    let cfg = TuiHintsConfig {
        enabled: true,
        max_shows_per_hint: 1,
        cooldown_secs: 60,
        min_interval_secs: 10,
    };
    let mut engine = HintEngine::with_empty_catalog(cfg);
    engine
        .register_plugin_hint("git", &make_plugin_hint("first", "First tip", 5))
        .expect("register first");
    let first = engine
        .evaluate(&ctx_at(10_000), None)
        .expect("first activates");
    assert_eq!(first.id, "git:first");

    engine
        .push_plugin_hint("git", &make_plugin_hint("second", "Second tip", 20))
        .expect("push second");
    let still_first = engine
        .evaluate(&ctx_at(15_000), None)
        .expect("active hint stays in single slot");
    assert_eq!(still_first.id, "git:first");

    assert!(engine.dismiss_active(None));
    assert!(engine.evaluate(&ctx_at(15_000), None).is_none());

    let second = engine
        .evaluate(&ctx_at(20_000), None)
        .expect("second activates after min_interval");
    assert_eq!(second.id, "git:second");

    assert!(engine.dismiss_active(None));
    engine
        .push_plugin_hint("git", &make_plugin_hint("second", "Second tip again", 20))
        .expect("re-push second");
    assert!(engine.evaluate(&ctx_at(100_000), None).is_none());
}

#[test]
fn non_contextual_triggers_are_capped_at_one_show_and_respect_zero_limit() {
    let cfg = TuiHintsConfig {
        enabled: true,
        max_shows_per_hint: 3,
        cooldown_secs: 0,
        min_interval_secs: 0,
    };
    let mut store = HintStore::in_memory();

    for (id, trigger) in [
        ("tip.always", HintTrigger::Always),
        ("tip.after_turn", HintTrigger::AfterTurnCount(1)),
    ] {
        assert!(!trigger.is_contextual());
        let mut engine = HintEngine::with_empty_catalog(cfg);
        engine.register(HintSpec {
            id: id.to_owned(),
            text: "General tip".to_owned(),
            priority: 5,
            trigger,
        });
        let ctx = HintContext {
            turn_count: 1,
            now_ms: 10_000,
            ..HintContext::default()
        };
        let first = engine
            .evaluate(&ctx, Some(&mut store))
            .expect("first show should succeed");
        assert_eq!(first.id, id);

        let mut reloaded = HintEngine::with_empty_catalog(cfg);
        reloaded.register(HintSpec {
            id: id.to_owned(),
            text: "General tip".to_owned(),
            priority: 5,
            trigger,
        });
        reloaded.load_from_store(&store);
        assert!(
            reloaded
                .evaluate(
                    &HintContext {
                        turn_count: 2,
                        now_ms: 100_000,
                        ..HintContext::default()
                    },
                    Some(&mut store),
                )
                .is_none(),
            "non-contextual trigger {id} must not recur after its first show"
        );
    }

    let zero_cfg = TuiHintsConfig {
        max_shows_per_hint: 0,
        ..cfg
    };
    let mut zero_engine = HintEngine::with_empty_catalog(zero_cfg);
    zero_engine.register(HintSpec {
        id: "tip.zero".to_owned(),
        text: "Never shown".to_owned(),
        priority: 5,
        trigger: HintTrigger::AfterTurnCount(1),
    });
    assert!(
        zero_engine
            .evaluate(
                &HintContext {
                    turn_count: 2,
                    now_ms: 10_000,
                    ..HintContext::default()
                },
                None,
            )
            .is_none()
    );
}

#[test]
fn mark_demonstrated_retires_dismisses_persists_and_loads_legacy_json() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("tui-hints.json");
    let legacy_json = r#"{"tip.legacy":{"shown_count":1,"last_shown_ms":1000,"dismissed":false}}"#;
    std::fs::write(&path, legacy_json).expect("write legacy hints json");

    let mut store = HintStore::open(&path);
    let legacy_records = store.load();
    let legacy = legacy_records
        .get("tip.legacy")
        .expect("legacy record should deserialize");
    assert_eq!(legacy.shown_count, 1);
    assert!(!legacy.dismissed);
    assert!(!legacy.demonstrated);

    let cfg = TuiHintsConfig {
        enabled: true,
        max_shows_per_hint: 3,
        cooldown_secs: 0,
        min_interval_secs: 0,
    };
    let mut engine = HintEngine::with_empty_catalog(cfg);
    engine.register(HintSpec {
        id: "tip.legacy".to_owned(),
        text: "Legacy contextual tip".to_owned(),
        priority: 10,
        trigger: HintTrigger::OnCollapsedTools,
    });
    engine.load_from_store(&store);

    let ctx = HintContext {
        has_collapsed_tools: true,
        now_ms: 50_000,
        ..HintContext::default()
    };
    let active = engine
        .evaluate(&ctx, Some(&mut store))
        .expect("legacy contextual hint should still activate");
    assert_eq!(active.id, "tip.legacy");

    assert!(engine.mark_demonstrated("tip.other", Some(&mut store)));
    assert_eq!(
        engine.active().map(|hint| hint.id.as_str()),
        Some("tip.legacy")
    );

    assert!(engine.mark_demonstrated("tip.legacy", Some(&mut store)));
    assert!(engine.active().is_none());
    assert!(!engine.mark_demonstrated("tip.legacy", Some(&mut store)));

    let mut reloaded = HintEngine::with_empty_catalog(cfg);
    reloaded.register(HintSpec {
        id: "tip.legacy".to_owned(),
        text: "Legacy contextual tip".to_owned(),
        priority: 10,
        trigger: HintTrigger::OnCollapsedTools,
    });
    reloaded.load_from_store(&store);
    assert!(reloaded.evaluate(&ctx, Some(&mut store)).is_none());

    let persisted = HintStore::open(&path).load();
    assert!(
        persisted
            .get("tip.legacy")
            .is_some_and(|record| record.demonstrated)
    );
}

#[test]
fn equal_priority_prefers_contextual_trigger_over_non_contextual() {
    let cfg = TuiHintsConfig {
        enabled: true,
        max_shows_per_hint: 2,
        cooldown_secs: 0,
        min_interval_secs: 0,
    };
    let ctx = HintContext {
        turn_count: 2,
        has_tool_error: true,
        now_ms: 10_000,
        ..HintContext::default()
    };

    for contextual_first in [false, true] {
        let mut engine = HintEngine::with_empty_catalog(cfg);
        let general = HintSpec {
            id: "tip.general".to_owned(),
            text: "General".to_owned(),
            priority: 15,
            trigger: HintTrigger::AfterTurnCount(1),
        };
        let contextual = HintSpec {
            id: "tip.contextual".to_owned(),
            text: "Contextual".to_owned(),
            priority: 15,
            trigger: HintTrigger::OnToolError,
        };
        if contextual_first {
            engine.register(contextual);
            engine.register(general);
        } else {
            engine.register(general);
            engine.register(contextual);
        }

        let selected = engine
            .evaluate(&ctx, None)
            .expect("contextual hint should win equal-priority tie");
        assert_eq!(
            selected.id, "tip.contextual",
            "contextual_first={contextual_first}"
        );
    }
}

#[test]
fn try_activate_contextual_respects_config_active_cooldown_and_retirement() {
    let mut disabled_cfg = test_config();
    disabled_cfg.enabled = false;
    let mut disabled = HintEngine::with_empty_catalog(disabled_cfg);
    assert!(
        disabled
            .try_activate_contextual(HINT_ID_CLEAR_INPUT, "Press Alt+U", 10_000, None)
            .is_none()
    );

    let mut engine = HintEngine::with_empty_catalog(test_config());
    let first = engine
        .try_activate_contextual(
            HINT_ID_CLEAR_INPUT,
            "Press Alt+U to clear the entire input",
            10_000,
            None,
        )
        .expect("contextual hint should activate");
    assert_eq!(first.id, HINT_ID_CLEAR_INPUT);
    assert_eq!(first.text, "Press Alt+U to clear the entire input");

    assert!(
        engine
            .try_activate_contextual("tip.other", "Other", 200_000, None)
            .is_none()
    );
    assert_eq!(
        engine.active().map(|h| h.id.as_str()),
        Some(HINT_ID_CLEAR_INPUT)
    );

    let mut store = HintStore::in_memory();
    let mut cooldown_engine = HintEngine::with_empty_catalog(test_config());
    assert!(
        cooldown_engine
            .try_activate_contextual(HINT_ID_CLEAR_INPUT, "Press Alt+U", 10_000, Some(&mut store))
            .is_some()
    );
    let mut reloaded = HintEngine::with_empty_catalog(test_config());
    reloaded.load_from_store(&store);
    assert!(
        reloaded
            .try_activate_contextual(HINT_ID_CLEAR_INPUT, "Press Alt+U", 40_000, Some(&mut store))
            .is_none()
    );
    assert!(
        reloaded
            .try_activate_contextual(HINT_ID_CLEAR_INPUT, "Press Alt+U", 70_000, Some(&mut store))
            .is_some()
    );
    assert!(reloaded.dismiss_active(Some(&mut store)));
    assert!(
        reloaded
            .try_activate_contextual(
                HINT_ID_CLEAR_INPUT,
                "Press Alt+U",
                200_000,
                Some(&mut store)
            )
            .is_none()
    );

    let mut demonstrated_engine = HintEngine::with_empty_catalog(test_config());
    assert!(
        demonstrated_engine
            .try_activate_contextual(HINT_ID_CLEAR_INPUT, "Press Alt+U", 10_000, None)
            .is_some()
    );
    assert!(demonstrated_engine.mark_demonstrated(HINT_ID_CLEAR_INPUT, None));
    assert!(demonstrated_engine.active().is_none());
    assert!(
        demonstrated_engine
            .try_activate_contextual(HINT_ID_CLEAR_INPUT, "Press Alt+U", 200_000, None)
            .is_none()
    );
}

#[test]
fn with_triggers_and_set_triggers_update_builtin_and_active_hints() {
    let mut triggers = TuiTriggerConfig {
        command: ':',
        shell: '$',
        ..TuiTriggerConfig::default()
    };
    let mut engine = HintEngine::with_triggers(test_config(), triggers);

    let tool_err_ctx = HintContext {
        has_tool_error: true,
        now_ms: 10_000,
        ..HintContext::default()
    };
    let active = engine
        .evaluate(&tool_err_ctx, None)
        .expect("tool error hint should activate");
    assert_eq!(active.text, "Use :rewind to roll back to an earlier turn");

    triggers.command = ';';
    triggers.shell = '%';
    engine.set_triggers_and_keymap(triggers, &Keymap::default());
    assert_eq!(
        engine.active().map(|hint| hint.text.as_str()),
        Some("Use ;rewind to roll back to an earlier turn")
    );

    let mut shell_engine = HintEngine::with_triggers(test_config(), triggers);
    let after_turn_ctx = HintContext {
        turn_count: 1,
        now_ms: 10_000,
        ..HintContext::default()
    };
    let shell_hint = shell_engine
        .evaluate(&after_turn_ctx, None)
        .expect("shell prefix hint should activate");
    assert_eq!(
        shell_hint.text,
        "Prefix a prompt with % to run a local shell command"
    );

    let mut custom_keymap = Keymap::default();
    custom_keymap.unbind_command(CommandId::ToggleExpand);
    custom_keymap.bind(
        "ctrl+t".parse::<KeySequence>().expect("ctrl+t"),
        CommandId::ToggleExpand,
    );
    custom_keymap.unbind_command(CommandId::OpenEditor);
    custom_keymap.bind(
        "ctrl+e".parse::<KeySequence>().expect("ctrl+e"),
        CommandId::OpenEditor,
    );
    let mut keymap_engine =
        HintEngine::with_triggers_and_keymap(test_config(), triggers, &custom_keymap);
    let collapsed_ctx = HintContext {
        has_collapsed_tools: true,
        now_ms: 10_000,
        ..HintContext::default()
    };
    let expand_hint = keymap_engine
        .evaluate(&collapsed_ctx, None)
        .expect("collapsed tool hint should activate");
    let expand_text = &expand_hint.text;
    assert!(
        expand_text.contains("Ctrl+T"),
        "expected rebound ToggleExpand label in {expand_text:?}"
    );

    let mut editor_engine =
        HintEngine::with_triggers_and_keymap(test_config(), triggers, &custom_keymap);
    let multiline_ctx = HintContext {
        has_long_input: true,
        now_ms: 10_000,
        ..HintContext::default()
    };
    let editor_hint = editor_engine
        .evaluate(&multiline_ctx, None)
        .expect("external editor hint should activate");
    let editor_text = &editor_hint.text;
    assert!(
        editor_text.contains("Ctrl+E"),
        "expected rebound OpenEditor label in {editor_text:?}"
    );
}

fn make_plugin_hint(id: &str, text: &str, priority: i32) -> PluginHint {
    PluginHint {
        id: id.to_owned(),
        text: text.to_owned(),
        priority,
    }
}
