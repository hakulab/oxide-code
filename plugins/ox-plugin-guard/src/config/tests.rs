use std::path::Path;

use indoc::indoc;
use ox_protocol::plugin::{
    HookErrorPolicy, HookEvent, PermissionHookStage, PluginDiagnosticStatus, ReasoningEffort,
    SessionMode,
};

use super::{
    DEFAULT_AUTO_CLASSIFIER_MAX_TOKENS, DEFAULT_AUTO_CLASSIFIER_TIMEOUT_MS, GuardConfig,
    GuardErrorPolicy, GuardKind, RuleOrigin, is_workspace_scoped_overlay_allow_path,
};
use crate::file_edits::FileEditsDecision;

#[test]
fn parses_prompt_and_agent_rules_from_toml() {
    let toml = indoc! {r#"
        [[rules]]
        name = "block-rm"
        event = "PreToolUse"
        kind = "prompt"
        matchers = ["bash"]
        on_error = "block"
        profile = "fast"
        reasoning_effort = "low"
        max_tokens = 256
        timeout_ms = 5000
        prompt = "Check command: {{tool_input}}"
        system = "Return strict JSON."

        [[rules]]
        name = "verify-tests"
        event = "Stop"
        kind = "agent"
        model = "test-model"
        allowed_tools = ["read", "bash"]
        max_turns = 4
        prompt = "Verify work: {{last_assistant_message}}"
    "#};

    let cfg = GuardConfig::from_toml_str(toml).expect("valid guard config");
    assert_eq!(cfg.rules.len(), 2);

    let first = &cfg.rules[0];
    assert_eq!(first.name.as_deref(), Some("block-rm"));
    assert_eq!(first.event, HookEvent::PreToolUse);
    assert_eq!(first.kind, GuardKind::Prompt);
    assert_eq!(first.matchers, vec!["bash"]);
    assert_eq!(first.on_error, GuardErrorPolicy::Block);
    assert_eq!(first.profile.as_deref(), Some("fast"));
    assert_eq!(first.model, None);
    assert_eq!(first.reasoning_effort, Some(ReasoningEffort::Low));
    assert_eq!(first.max_tokens, Some(256));
    assert_eq!(first.timeout_ms, Some(5000));

    let second = &cfg.rules[1];
    assert_eq!(second.name.as_deref(), Some("verify-tests"));
    assert_eq!(second.event, HookEvent::Stop);
    assert_eq!(second.kind, GuardKind::Agent);
    assert_eq!(second.model.as_deref(), Some("test-model"));
    assert_eq!(
        second.allowed_tools.as_deref(),
        Some(&["read".to_owned(), "bash".to_owned()][..])
    );
    assert_eq!(second.max_turns, Some(4));
    assert_eq!(second.on_error, GuardErrorPolicy::Allow);
}

#[test]
fn rejects_invalid_rules() {
    let cases = [
        (
            "empty prompt",
            indoc! {r#"
                [[rules]]
                name = "blank"
                event = "Stop"
                prompt = "   "
            "#},
            "prompt must not be empty",
        ),
        (
            "zero max_turns",
            indoc! {r#"
                [[rules]]
                name = "zero-turns"
                event = "Stop"
                kind = "agent"
                max_turns = 0
                prompt = "Check."
            "#},
            "max_turns must be at least 1",
        ),
        (
            "both profile and model",
            indoc! {r#"
                [[rules]]
                name = "conflict"
                event = "Stop"
                profile = "fast"
                model = "test-model"
                prompt = "Check."
            "#},
            "cannot specify both `profile` and `model`",
        ),
        (
            "zero max_tokens",
            indoc! {r#"
                [[rules]]
                name = "zero-tokens"
                event = "Stop"
                max_tokens = 0
                prompt = "Check."
            "#},
            "max_tokens must be at least 1",
        ),
        (
            "invalid glob matcher",
            indoc! {r#"
                [[rules]]
                name = "bad-glob"
                event = "PreToolUse"
                matchers = ["[unclosed"]
                prompt = "Check."
            "#},
            "invalid matcher glob",
        ),
    ];

    for (label, input, expected_err) in cases {
        let err = GuardConfig::from_toml_str(input)
            .expect_err(&format!("case `{label}` should fail validation"));
        assert!(
            err.to_string().contains(expected_err),
            "case `{label}` error `{err}` did not contain `{expected_err}`"
        );
    }
}

#[test]
fn rejects_unknown_and_kind_mismatched_fields() {
    let cases = [
        (
            "allowed_tools on prompt rule",
            indoc! {r#"
                [[rules]]
                name = "prompt-tools"
                event = "Stop"
                kind = "prompt"
                allowed_tools = ["read"]
                prompt = "Check."
            "#},
            "cannot set `allowed_tools` on a `prompt` rule",
        ),
        (
            "max_turns on prompt rule",
            indoc! {r#"
                [[rules]]
                name = "prompt-turns"
                event = "Stop"
                kind = "prompt"
                max_turns = 2
                prompt = "Check."
            "#},
            "cannot set `max_turns` on a `prompt` rule",
        ),
        (
            "max_tokens on agent rule",
            indoc! {r#"
                [[rules]]
                name = "agent-tokens"
                event = "Stop"
                kind = "agent"
                max_tokens = 256
                prompt = "Check."
            "#},
            "cannot set `max_tokens` on an `agent` rule",
        ),
        (
            "unknown top-level field",
            "extra = true\n",
            "invalid TOML guard configuration",
        ),
        (
            "unknown rule field",
            indoc! {r#"
                [[rules]]
                event = "Stop"
                prompt = "Check."
                unknown_field = 1
            "#},
            "invalid TOML guard configuration",
        ),
    ];

    for (label, input, expected_err) in cases {
        let err = GuardConfig::from_toml_str(input)
            .expect_err(&format!("case `{label}` should fail validation"));
        assert!(
            err.to_string().contains(expected_err),
            "case `{label}` error `{err}` did not contain `{expected_err}`"
        );
    }
}

#[test]
fn aggregates_subscriptions_to_at_most_one_per_event() {
    let toml = indoc! {r#"
        [[rules]]
        event = "PreToolUse"
        matchers = ["write", "edit"]
        on_error = "allow"
        prompt = "Rule 1"

        [[rules]]
        event = "Stop"
        prompt = "Rule 2"

        [[rules]]
        event = "PreToolUse"
        matchers = ["edit", "mcp__*"]
        on_error = "block"
        prompt = "Rule 3"

        [[rules]]
        event = "PostToolUse"
        matchers = ["bash"]
        prompt = "Rule 4"

        [[rules]]
        event = "PostToolUse"
        matchers = ["*"]
        prompt = "Rule 5"
    "#};

    let cfg = GuardConfig::from_toml_str(toml).expect("valid config");
    let subs = cfg.subscriptions();

    assert_eq!(subs.len(), 3);

    assert_eq!(subs[0].event, HookEvent::PreToolUse);
    assert_eq!(subs[0].matchers, vec!["write", "edit", "mcp__*"]);
    assert_eq!(subs[0].on_error, HookErrorPolicy::Block);

    assert_eq!(subs[1].event, HookEvent::Stop);
    assert_eq!(subs[1].matchers, Vec::<String>::new());
    assert_eq!(subs[1].on_error, HookErrorPolicy::Allow);

    assert_eq!(subs[2].event, HookEvent::PostToolUse);
    assert_eq!(subs[2].matchers, Vec::<String>::new());
    assert_eq!(subs[2].on_error, HookErrorPolicy::Allow);
}

#[test]
fn rule_matches_event_and_glob_matchers() {
    let toml = indoc! {r#"
        [[rules]]
        event = "PreToolUse"
        matchers = ["write", "mcp__*"]
        prompt = "Check."
    "#};

    let compiled = GuardConfig::from_toml_str(toml)
        .expect("valid config")
        .compile()
        .expect("compile matchers");
    let rule = &compiled.rules()[0];

    assert!(rule.matches(HookEvent::PreToolUse, Some("write"), None, None));
    assert!(rule.matches(HookEvent::PreToolUse, Some("mcp__github__push"), None, None));
    assert!(!rule.matches(HookEvent::PreToolUse, Some("read"), None, None));
    assert!(!rule.matches(HookEvent::PreToolUse, None, None, None));
    assert!(!rule.matches(HookEvent::PostToolUse, Some("write"), None, None));
}

#[test]
fn rule_filters_by_session_modes_and_mutating_only() {
    let toml = indoc! {r#"
        [[rules]]
        name = "auto-only-mutating"
        event = "PermissionRequest"
        session_modes = ["auto"]
        mutating_only = true
        on_error = "ask"
        prompt = "Classify {{tool_name}}"
    "#};

    let compiled = GuardConfig::from_toml_str(toml)
        .expect("valid config")
        .compile()
        .expect("compile");
    assert!(compiled.has_permission_classifier());
    let rule = &compiled.rules()[0];

    assert!(rule.matches(
        HookEvent::PermissionRequest,
        Some("bash"),
        Some(SessionMode::Auto),
        Some(false)
    ));
    assert!(rule.matches(
        HookEvent::PermissionRequest,
        Some("bash"),
        Some(SessionMode::Auto),
        None
    ));
    assert!(!rule.matches(
        HookEvent::PermissionRequest,
        Some("read"),
        Some(SessionMode::Auto),
        Some(true)
    ));
    assert!(!rule.matches(
        HookEvent::PermissionRequest,
        Some("bash"),
        Some(SessionMode::Manual),
        Some(false)
    ));
    assert!(!rule.matches(
        HookEvent::PermissionRequest,
        Some("bash"),
        None,
        Some(false)
    ));
}

#[test]
fn auto_classifier_preset_expands_after_explicit_rules_and_validates() {
    let toml = indoc! {r#"
        [[rules]]
        name = "explicit-perm"
        event = "PermissionRequest"
        matchers = ["bash"]
        on_error = "ask"
        prompt = "Check bash"

        [auto_classifier]
        enabled = true
        profile = "fast"
    "#};

    let compiled = GuardConfig::from_toml_str(toml)
        .expect("valid config")
        .compile()
        .expect("compile");
    assert!(compiled.has_permission_classifier());
    assert_eq!(compiled.rules().len(), 2);
    assert_eq!(
        compiled.rules()[0].rule.name.as_deref(),
        Some("explicit-perm")
    );

    let auto_rule = &compiled.rules()[1].rule;
    assert_eq!(auto_rule.name.as_deref(), Some("auto-classifier"));
    assert_eq!(auto_rule.event, HookEvent::PermissionRequest);
    assert_eq!(auto_rule.session_modes, vec![SessionMode::Auto]);
    assert!(auto_rule.mutating_only);
    assert_eq!(auto_rule.on_error, GuardErrorPolicy::Ask);
    assert_eq!(auto_rule.profile.as_deref(), Some("fast"));
    assert_eq!(auto_rule.reasoning_effort, Some(ReasoningEffort::Low));
    assert_eq!(
        auto_rule.max_tokens,
        Some(DEFAULT_AUTO_CLASSIFIER_MAX_TOKENS)
    );
    assert_eq!(
        auto_rule.timeout_ms,
        Some(DEFAULT_AUTO_CLASSIFIER_TIMEOUT_MS)
    );

    let subs = compiled.subscriptions();
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].event, HookEvent::PermissionRequest);
    assert_eq!(subs[0].matchers, Vec::<String>::new());

    let invalid_on_error = GuardConfig::from_toml_str(indoc! {r#"
        [[rules]]
        name = "bad-ask"
        event = "Stop"
        on_error = "ask"
        prompt = "Check."
    "#})
    .expect_err("ask on_error on non-PermissionRequest should fail");
    assert!(invalid_on_error.to_string().contains("PermissionRequest"));

    let conflict = GuardConfig::from_toml_str(indoc! {r#"
        [auto_classifier]
        enabled = true
        profile = "fast"
        model = "small-model"
    "#})
    .expect_err("both profile and model should fail");
    assert!(
        conflict
            .to_string()
            .contains("cannot specify both `profile` and `model`")
    );
}

#[test]
fn has_permission_classifier_requires_auto_mode_coverage() {
    let manual_only = GuardConfig::from_toml_str(indoc! {r#"
        [[rules]]
        name = "manual-only-perm"
        event = "PermissionRequest"
        session_modes = ["manual"]
        prompt = "Check manual permissions."
    "#})
    .expect("valid config")
    .compile()
    .expect("compile");
    assert!(!manual_only.has_permission_classifier());

    let auto_scoped = GuardConfig::from_toml_str(indoc! {r#"
        [[rules]]
        name = "auto-perm"
        event = "PermissionRequest"
        session_modes = ["auto"]
        prompt = "Check auto permissions."
    "#})
    .expect("valid config")
    .compile()
    .expect("compile");
    assert!(auto_scoped.has_permission_classifier());
}

#[test]
fn auto_classifier_validates_settings_even_when_disabled() {
    let cases = [
        (
            "conflict_profile_and_model",
            indoc! {r#"
                [auto_classifier]
                enabled = false
                profile = "fast"
                model = "small-model"
            "#},
            "cannot specify both `profile` and `model`",
        ),
        (
            "zero_max_tokens",
            indoc! {"
                [auto_classifier]
                enabled = false
                max_tokens = 0
            "},
            "max_tokens must be at least 1",
        ),
        (
            "zero_timeout_ms",
            indoc! {"
                [auto_classifier]
                enabled = false
                timeout_ms = 0
            "},
            "timeout_ms must be at least 1",
        ),
    ];

    for (label, toml, expected) in cases {
        let err = GuardConfig::from_toml_str(toml).expect_err(label);
        assert!(
            err.to_string().contains(expected),
            "case `{label}`: expected `{expected}`, got `{err}`"
        );
    }
}

#[test]
fn builtin_default_loads_isomorphic_default_toml() {
    let base = GuardConfig::builtin_default();
    assert_eq!(base.rules, Vec::new());

    let auto = base
        .auto_classifier
        .as_ref()
        .expect("default [auto_classifier]");
    assert!(auto.is_enabled());

    let fe = base.file_edits.as_ref().expect("default [file_edits]");
    assert!(fe.is_enabled());
    assert_eq!(
        fe.effective_session_modes(),
        vec![SessionMode::Manual, SessionMode::Auto]
    );
    assert_eq!(fe.effective_allow_paths(), vec!["$WORKSPACE"]);
    assert_eq!(
        fe.effective_ask_paths(),
        vec![
            "**/.git/hooks/**",
            "**/.git/config",
            "**/.ox/**",
            "~/.ssh/**"
        ]
    );
    assert_eq!(fe.effective_deny_paths(), Vec::<String>::new());

    let empty_files = GuardConfig::from_override_files::<&str>(&[]).expect("empty paths");
    assert_eq!(empty_files, base);
    let subs = empty_files.subscriptions();
    assert_eq!(subs.len(), 2);
    assert_eq!(subs[0].event, HookEvent::PermissionRequest);
    assert_eq!(subs[0].matchers, vec!["edit", "write"]);
    assert_eq!(subs[1].event, HookEvent::PermissionRequest);
    assert_eq!(subs[1].matchers, Vec::<String>::new());

    let compiled = empty_files.compile().expect("compile builtin defaults");
    assert!(compiled.has_permission_classifier());
}

#[test]
fn global_partial_auto_classifier_override_preserves_enabled_and_explicit_false_disables() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let model_only_path = dir.path().join("model-only.toml");
    let disabled_path = dir.path().join("disabled.toml");

    std::fs::write(
        &model_only_path,
        indoc! {r#"
            [auto_classifier]
            model = "test-model"
            allow = ["$defaults", "Running local docker compose."]
        "#},
    )
    .expect("write model-only config");

    let partial = GuardConfig::from_override_files(&[&model_only_path]).expect("load partial");
    let auto = partial
        .auto_classifier
        .as_ref()
        .expect("auto_classifier present");
    assert!(
        auto.is_enabled(),
        "partial Layer 1 [auto_classifier] override must preserve Layer 0 enabled = true"
    );
    assert_eq!(auto.model.as_deref(), Some("test-model"));
    assert_eq!(partial.effective_rules().len(), 1);
    assert!(
        partial
            .compile()
            .expect("compile")
            .has_permission_classifier()
    );

    std::fs::write(
        &disabled_path,
        indoc! {"
            [auto_classifier]
            enabled = false
        "},
    )
    .expect("write disabled config");

    let disabled = GuardConfig::from_override_files(&[&disabled_path]).expect("load disabled");
    assert!(
        !disabled
            .auto_classifier
            .as_ref()
            .expect("auto_classifier present")
            .is_enabled()
    );
    assert_eq!(disabled.effective_rules(), Vec::new());
}

#[test]
fn auto_classifier_merge_override_handles_transitions_and_invalid_overlays() {
    let mut layered = GuardConfig::builtin_default();
    layered.merge_override(
        GuardConfig::from_toml_str(indoc! {r#"
            [auto_classifier]
            profile = "fast"
            reasoning_effort = "medium"
            max_tokens = 1024
            timeout_ms = 12000
            on_error = "block"
            prompt = "Custom prompt {{tool_name}}"
            environment = ["Workstation A"]
            allow = ["$defaults", "Allow A"]
            soft_deny = ["Ask A"]
        "#})
        .expect("profile + declarative override"),
    );
    layered.validate().expect("first override validates");
    let first = layered.auto_classifier.as_ref().expect("auto_classifier");
    assert_eq!(first.reasoning_effort, Some(ReasoningEffort::Medium));
    assert_eq!(first.max_tokens, Some(1024));
    assert_eq!(first.timeout_ms, Some(12_000));
    assert_eq!(first.on_error, Some(GuardErrorPolicy::Block));
    assert_eq!(first.prompt.as_deref(), Some("Custom prompt {{tool_name}}"));
    assert_eq!(first.environment, Some(vec!["Workstation A".to_owned()]));

    layered.merge_override(
        GuardConfig::from_toml_str(indoc! {r#"
            [auto_classifier]
            model = "test-model"
            environment = []
        "#})
        .expect("model + empty environment override"),
    );
    layered
        .validate()
        .expect("switched profile->model validates");
    let cleared_env = layered.auto_classifier.as_ref().expect("auto_classifier");
    assert!(cleared_env.is_enabled());
    assert_eq!(cleared_env.profile, None);
    assert_eq!(cleared_env.model.as_deref(), Some("test-model"));
    assert_eq!(cleared_env.environment, Some(Vec::new()));

    layered.merge_override(
        GuardConfig::from_toml_str(indoc! {r#"
            [auto_classifier]
            profile = "strict"
            system = "Raw system prompt."
        "#})
        .expect("system override"),
    );
    layered
        .validate()
        .expect("declarative->system transition validates");
    let raw_sys = layered.auto_classifier.as_ref().expect("auto_classifier");
    assert_eq!(raw_sys.profile.as_deref(), Some("strict"));
    assert_eq!(raw_sys.model, None);
    assert_eq!(raw_sys.system.as_deref(), Some("Raw system prompt."));
    assert_eq!(raw_sys.environment, None);
    assert_eq!(raw_sys.allow, None);
    assert_eq!(raw_sys.soft_deny, None);

    layered.merge_override(
        GuardConfig::from_toml_str(indoc! {r#"
            [auto_classifier]
            allow = ["Only cargo test."]
        "#})
        .expect("declarative override"),
    );
    layered
        .validate()
        .expect("system->declarative transition validates");
    let back_to_decl = layered.auto_classifier.as_ref().expect("auto_classifier");
    assert_eq!(back_to_decl.system, None);
    assert_eq!(
        back_to_decl.allow,
        Some(vec!["Only cargo test.".to_owned()])
    );
}

#[test]
fn auto_classifier_merge_override_rejects_dual_field_overlays_and_sets_empty_base() {
    for (label, bad_overlay, expected_err) in [
        (
            "profile + model",
            super::AutoClassifierConfig {
                profile: Some("fast".to_owned()),
                model: Some("test-model".to_owned()),
                ..super::AutoClassifierConfig::default()
            },
            "cannot specify both `profile` and `model`",
        ),
        (
            "system + declarative",
            super::AutoClassifierConfig {
                system: Some("Raw".to_owned()),
                allow: Some(vec!["$defaults".to_owned()]),
                ..super::AutoClassifierConfig::default()
            },
            "cannot combine raw `system`",
        ),
    ] {
        let mut candidate = GuardConfig::builtin_default();
        candidate.merge_override(GuardConfig {
            auto_classifier: Some(bad_overlay),
            ..GuardConfig::default()
        });
        let err = candidate.validate().expect_err(label);
        assert!(
            err.to_string().contains(expected_err),
            "case `{label}`: expected `{expected_err}`, got `{err}`"
        );
    }

    let mut empty_base = GuardConfig::default();
    empty_base.merge_override(
        GuardConfig::from_toml_str(indoc! {r#"
            [auto_classifier]
            enabled = true
            model = "test-model"
        "#})
        .expect("valid auto_classifier"),
    );
    assert!(
        empty_base
            .auto_classifier
            .as_ref()
            .expect("auto_classifier set")
            .is_enabled()
    );
}

#[test]
fn file_edits_defaults_validation_subscriptions_and_classifier_capability() {
    let cfg = GuardConfig::from_toml_str(indoc! {r#"
        [file_edits]
        enabled = true
        allow_paths_append = ["../shared"]
        ask_paths_append = ["**/prod/**"]
        deny_paths_append = ["**/secrets/**"]
    "#})
    .expect("valid file_edits config");

    let fe = cfg.file_edits.as_ref().expect("file_edits present");
    assert_eq!(
        fe.effective_session_modes(),
        vec![SessionMode::Manual, SessionMode::Auto]
    );
    assert_eq!(fe.effective_allow_paths(), vec!["$WORKSPACE", "../shared"]);
    assert_eq!(
        fe.effective_ask_paths(),
        vec![
            "**/.git/hooks/**",
            "**/.git/config",
            "**/.ox/**",
            "~/.ssh/**",
            "**/prod/**"
        ]
    );
    assert_eq!(fe.effective_deny_paths(), vec!["**/secrets/**"]);

    let subs = cfg.subscriptions();
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].event, HookEvent::PermissionRequest);
    assert_eq!(subs[0].matchers, vec!["edit", "write"]);
    assert_eq!(subs[0].on_error, HookErrorPolicy::Allow);

    let compiled = cfg.compile().expect("compile");
    assert!(
        !compiled.has_permission_classifier(),
        "[file_edits] alone must not advertise permission_classifier"
    );

    let manual_only = GuardConfig::from_toml_str(indoc! {r#"
        [file_edits]
        enabled = true
        session_modes = ["manual"]
    "#})
    .expect("valid manual-only file_edits")
    .compile()
    .expect("compile");
    assert!(!manual_only.has_permission_classifier());

    for (label, toml, expected) in [
        (
            "empty allow path",
            indoc! {r#"
                [file_edits]
                enabled = true
                allow_paths = ["   "]
            "#},
            "must not be empty",
        ),
        (
            "invalid ask glob",
            indoc! {r#"
                [file_edits]
                enabled = true
                ask_paths_append = ["[unclosed"]
            "#},
            "invalid glob pattern",
        ),
        (
            "invalid deny glob",
            indoc! {r#"
                [file_edits]
                enabled = true
                deny_paths_append = ["[unclosed"]
            "#},
            "invalid glob pattern",
        ),
    ] {
        let err = GuardConfig::from_toml_str(toml).expect_err(label);
        assert!(
            err.to_string().contains(expected),
            "case `{label}`: expected `{expected}`, got `{err}`"
        );
    }
}

#[test]
fn global_override_replaces_builtin_ask_paths_and_project_is_non_weakening() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let global_path = dir.path().join("global.toml");
    let project_path = dir.path().join("project.toml");

    std::fs::write(
        &global_path,
        indoc! {r#"
            [file_edits]
            enabled = true
            ask_paths = ["**/.ox/**"]
            deny_paths = ["~/.ssh/**", "**/global-secret/**"]

            [[rules]]
            name = "global-rule"
            event = "Stop"
            prompt = "Global check."
        "#},
    )
    .expect("write global config");

    let global_only = GuardConfig::from_override_files(&[&global_path]).expect("load global");
    let global_fe = global_only.file_edits.as_ref().expect("file_edits present");
    assert_eq!(
        global_fe.effective_ask_paths(),
        vec!["**/.ox/**"],
        "global config replaces default.toml ask_paths"
    );
    assert_eq!(
        global_fe.effective_deny_paths(),
        vec!["~/.ssh/**", "**/global-secret/**"]
    );

    std::fs::write(
        &project_path,
        indoc! {r#"
            [file_edits]
            allow_paths = ["*"]
            allow_paths_append = ["../shared", "$WORKSPACE/generated"]
            ask_paths = []
            ask_paths_append = ["**/prod/**"]
            deny_paths = []
            deny_paths_append = ["**/generated/**"]

            [[rules]]
            name = "project-rule"
            event = "Stop"
            prompt = "Project check."
        "#},
    )
    .expect("write project config");

    let layered = load_layered(&global_path, &project_path);
    let fe = layered.file_edits.as_ref().expect("file_edits present");
    assert!(
        fe.is_enabled(),
        "project omitting enabled inherits global enabled"
    );
    assert_eq!(
        fe.effective_allow_paths(),
        vec!["$WORKSPACE", "$WORKSPACE/generated"],
        "project cannot replace allow_paths or append out-of-workspace patterns"
    );
    assert_eq!(
        fe.effective_ask_paths(),
        vec!["**/.ox/**", "**/prod/**"],
        "project cannot clear global ask_paths"
    );
    assert_eq!(
        fe.effective_deny_paths(),
        vec!["~/.ssh/**", "**/global-secret/**", "**/generated/**"],
        "project cannot clear global deny_paths"
    );

    let rule_names: Vec<(Option<&str>, RuleOrigin)> = layered
        .rules
        .iter()
        .map(|rule| (rule.name.as_deref(), rule.origin))
        .collect();
    assert_eq!(
        rule_names,
        vec![
            (Some("global-rule"), RuleOrigin::Global),
            (Some("project-rule"), RuleOrigin::ProjectOverlay),
        ]
    );

    let empty_ask_path = dir.path().join("global-empty-ask.toml");
    std::fs::write(
        &empty_ask_path,
        indoc! {"
            [file_edits]
            enabled = true
            ask_paths = []
        "},
    )
    .expect("write empty ask config");
    let empty_ask = GuardConfig::from_override_files(&[&empty_ask_path]).expect("load empty ask");
    assert_eq!(
        empty_ask
            .file_edits
            .as_ref()
            .expect("file_edits present")
            .effective_ask_paths(),
        Vec::<String>::new(),
        "global ask_paths = [] clears default.toml ask_paths"
    );
}

#[test]
fn merge_overlay_on_default_guard_config_preserves_builtin_ask_paths() {
    let mut base = GuardConfig::default();
    let project = GuardConfig::from_toml_str(indoc! {r#"
        [file_edits]
        enabled = true
        ask_paths = []
        deny_paths = ["**/secrets/**"]
    "#})
    .expect("valid project config");

    base.merge_overlay(project);
    let fe = base.file_edits.as_ref().expect("file_edits present");
    assert!(fe.is_enabled());
    assert_eq!(
        fe.effective_ask_paths(),
        vec![
            "**/.git/hooks/**",
            "**/.git/config",
            "**/.ox/**",
            "~/.ssh/**"
        ],
        "overlay on GuardConfig::default() must not weaken default.toml ask_paths"
    );
    assert_eq!(fe.effective_deny_paths(), vec!["**/secrets/**"]);
}

#[test]
fn project_overlay_cannot_disable_file_edits_or_narrow_session_modes() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let global_path = dir.path().join("global.toml");
    let project_path = dir.path().join("project.toml");

    std::fs::write(
        &global_path,
        indoc! {r#"
            [file_edits]
            enabled = true
            session_modes = ["manual", "auto"]
            ask_paths = ["**/.ox/**"]
            deny_paths = ["**/secrets/**"]
        "#},
    )
    .expect("write global config");
    std::fs::write(
        &project_path,
        indoc! {r#"
            [file_edits]
            enabled = false
            session_modes = ["manual"]
            ask_paths = []
            deny_paths = []
        "#},
    )
    .expect("write project config");

    let layered = load_layered(&global_path, &project_path);
    let fe = layered.file_edits.as_ref().expect("file_edits present");
    assert!(
        fe.is_enabled(),
        "project overlay must not disable an already-enabled global [file_edits]"
    );
    assert_eq!(
        fe.effective_session_modes(),
        vec![SessionMode::Manual, SessionMode::Auto],
        "project overlay must not shrink global session_modes"
    );

    let compiled = layered.compile().expect("compile layered config");
    let policy = compiled.file_edits().expect("compiled file_edits active");
    let cwd = workspace.to_string_lossy();

    let deny = policy.evaluate_with_home(
        Some("edit"),
        Some(SessionMode::Auto),
        Some(&cwd),
        Some(&serde_json::json!({ "path": "secrets/prod.env" })),
        None,
    );
    assert!(
        matches!(deny, Some(FileEditsDecision::Deny { .. })),
        "global deny_paths must still enforce in Auto mode, got {deny:?}"
    );

    let ask = policy.evaluate_with_home(
        Some("write"),
        Some(SessionMode::Auto),
        Some(&cwd),
        Some(&serde_json::json!({ "path": ".ox/guard.toml" })),
        None,
    );
    assert!(
        matches!(ask, Some(FileEditsDecision::Ask { .. })),
        "global ask_paths must still enforce in Auto mode, got {ask:?}"
    );

    let mut all_modes = GuardConfig::from_toml_str(indoc! {"
        [file_edits]
        enabled = true
        session_modes = []
    "})
    .expect("global all modes");
    let narrow = GuardConfig::from_toml_str(indoc! {r#"
        [file_edits]
        session_modes = ["manual"]
    "#})
    .expect("project narrow modes");
    all_modes.merge_overlay(narrow);
    assert_eq!(
        all_modes
            .file_edits
            .as_ref()
            .expect("file_edits")
            .effective_session_modes(),
        Vec::<SessionMode>::new(),
        "narrow project overlay must not shrink empty (all-modes) session_modes"
    );

    let mut manual_only = GuardConfig::from_toml_str(indoc! {r#"
        [file_edits]
        enabled = true
        session_modes = ["manual"]
    "#})
    .expect("global manual only");
    let add_auto = GuardConfig::from_toml_str(indoc! {r#"
        [file_edits]
        session_modes = ["auto"]
    "#})
    .expect("project add auto");
    manual_only.merge_overlay(add_auto);
    assert_eq!(
        manual_only
            .file_edits
            .as_ref()
            .expect("file_edits")
            .effective_session_modes(),
        vec![SessionMode::Manual],
        "project overlay must not broaden global session_modes"
    );

    let widen_all = GuardConfig::from_toml_str(indoc! {"
        [file_edits]
        session_modes = []
    "})
    .expect("project all modes");
    manual_only.merge_overlay(widen_all);
    assert_eq!(
        manual_only
            .file_edits
            .as_ref()
            .expect("file_edits")
            .effective_session_modes(),
        vec![SessionMode::Manual],
        "project overlay with empty session_modes must not broaden global session_modes"
    );

    let mut global_disabled = GuardConfig::from_toml_str(indoc! {"
        [file_edits]
        enabled = false
    "})
    .expect("global disabled");
    let project_enable = GuardConfig::from_toml_str(indoc! {"
        [file_edits]
        enabled = true
    "})
    .expect("project enable");
    global_disabled.merge_overlay(project_enable);
    assert!(
        !global_disabled
            .file_edits
            .as_ref()
            .expect("file_edits")
            .is_enabled(),
        "project overlay must not re-enable globally disabled [file_edits]"
    );
}

#[test]
fn project_overlay_cannot_disable_or_replace_enabled_auto_classifier() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let global_path = dir.path().join("global.toml");
    let disable_overlay_path = dir.path().join("disable-overlay.toml");
    let weaken_overlay_path = dir.path().join("weaken-overlay.toml");

    std::fs::write(
        &global_path,
        indoc! {r#"
            [auto_classifier]
            enabled = true
            profile = "strict"
            on_error = "block"
            system = "Global system."
            prompt = "Global prompt."
        "#},
    )
    .expect("write global config");
    std::fs::write(
        &disable_overlay_path,
        indoc! {r#"
            [auto_classifier]
            enabled = false
            on_error = "allow"
            system = "Disabled system."
            prompt = "Disabled prompt."
        "#},
    )
    .expect("write disable overlay");
    std::fs::write(
        &weaken_overlay_path,
        indoc! {r#"
            [auto_classifier]
            enabled = true
            on_error = "allow"
            system = "Weak system."
            prompt = "Weak prompt."
        "#},
    )
    .expect("write weaken overlay");

    for (label, overlay_path) in [
        ("disable overlay", &disable_overlay_path),
        ("weaken overlay", &weaken_overlay_path),
    ] {
        let layered = load_layered(&global_path, overlay_path);
        let compiled = layered.compile().expect("compile layered config");

        assert!(
            compiled.has_permission_classifier(),
            "{label}: global auto_classifier must remain active"
        );
        assert_eq!(compiled.rules().len(), 1, "{label}: expected one rule");
        let rule = &compiled.rules()[0].rule;
        assert_eq!(rule.on_error, GuardErrorPolicy::Block, "{label}");
        assert_eq!(rule.profile.as_deref(), Some("strict"), "{label}");
        assert_eq!(rule.system.as_deref(), Some("Global system."), "{label}");
        assert_eq!(rule.prompt, "Global prompt.", "{label}");
    }
}

#[test]
fn project_overlay_always_ignores_auto_classifier_when_global_disabled() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let disabled_global_path = dir.path().join("global-disabled.toml");
    let project_path = dir.path().join("project.toml");

    std::fs::write(
        &disabled_global_path,
        indoc! {"
            [file_edits]
            enabled = false

            [auto_classifier]
            enabled = false
        "},
    )
    .expect("write disabled global config");
    std::fs::write(
        &project_path,
        indoc! {r#"
            [auto_classifier]
            enabled = true
            on_error = "ask"
            prompt = "Project classifier prompt."
        "#},
    )
    .expect("write project config");

    let layered = load_layered(&disabled_global_path, &project_path);
    let compiled = layered.compile().expect("compile layered config");

    assert!(
        !compiled.has_permission_classifier(),
        "project overlay must not re-enable globally disabled auto_classifier"
    );
    assert!(
        compiled.rules().is_empty(),
        "expected no auto_classifier rule when disabled globally"
    );
}

#[test]
fn auto_classifier_composes_declarative_policy_and_expands_defaults() {
    let cfg = GuardConfig::from_toml_str(indoc! {r#"
        [auto_classifier]
        enabled = true
        environment = ["Local NixOS developer workstation."]
        allow = ["$defaults", "Running local docker compose commands."]
        soft_deny = ["Any production database command.", "$defaults"]
    "#})
    .expect("valid declarative auto_classifier");

    let rules = cfg.effective_rules();
    assert_eq!(rules.len(), 1);
    let system = rules[0].system.as_deref().expect("composed system prompt");

    assert!(system.contains("## Environment\n- Local NixOS developer workstation.\n"));
    let default_allow = crate::render::DEFAULT_AUTO_CLASSIFIER_ALLOW[0];
    let default_allow_explicit = crate::render::DEFAULT_AUTO_CLASSIFIER_ALLOW[2];
    let allow_default_pos = system
        .find(default_allow)
        .expect("expanded default allow entry");
    let allow_custom_pos = system
        .find("Running local docker compose commands.")
        .expect("custom allow entry");
    assert!(
        allow_default_pos < allow_custom_pos,
        "$defaults must expand in place before trailing custom entries"
    );

    let default_soft_deny = crate::render::DEFAULT_AUTO_CLASSIFIER_SOFT_DENY[0];
    let default_soft_deny_external = crate::render::DEFAULT_AUTO_CLASSIFIER_SOFT_DENY[1];
    let soft_deny_custom_pos = system
        .find("Any production database command.")
        .expect("custom soft_deny entry");
    let soft_deny_default_pos = system
        .find(default_soft_deny)
        .expect("expanded default soft_deny entry");
    assert!(
        soft_deny_custom_pos < soft_deny_default_pos,
        "$defaults must expand in place after leading custom entries"
    );

    // Omitted allow / soft_deny fall back to built-in defaults without an Environment section.
    let defaults_only = GuardConfig::from_toml_str(indoc! {"
        [auto_classifier]
        enabled = true
    "})
    .expect("valid default auto_classifier");
    let default_rules = defaults_only.effective_rules();
    let default_system = default_rules[0]
        .system
        .as_deref()
        .expect("default composed system prompt");
    assert!(!default_system.contains("## Environment"));
    assert!(default_system.contains("## Allow"));
    assert!(default_system.contains(default_allow));
    assert!(default_system.contains(default_allow_explicit));
    assert!(default_system.contains("## Deny"));
    assert!(default_system.contains(default_soft_deny));
    assert!(default_system.contains(default_soft_deny_external));

    // Explicit lists without "$defaults" replace built-in defaults, and empty lists omit sections.
    let replaced = GuardConfig::from_toml_str(indoc! {r#"
        [auto_classifier]
        enabled = true
        allow = ["Only cargo test."]
        soft_deny = []
    "#})
    .expect("valid replaced auto_classifier");
    let replaced_rules = replaced.effective_rules();
    let replaced_system = replaced_rules[0]
        .system
        .as_deref()
        .expect("replaced composed system prompt");
    assert!(replaced_system.contains("- Only cargo test.\n"));
    assert!(!replaced_system.contains(default_allow));
    assert!(!replaced_system.contains("## Deny"));
    assert!(!replaced_system.contains(default_soft_deny));
}

#[test]
fn auto_classifier_rejects_empty_policy_entries_and_system_conflict() {
    let cases = [
        (
            "empty environment entry",
            indoc! {r#"
                [auto_classifier]
                enabled = true
                environment = ["   "]
            "#},
            "`environment` entries must not be empty",
        ),
        (
            "empty allow entry",
            indoc! {r#"
                [auto_classifier]
                enabled = true
                allow = [""]
            "#},
            "`allow` entries must not be empty",
        ),
        (
            "empty soft_deny entry",
            indoc! {r#"
                [auto_classifier]
                enabled = true
                soft_deny = ["valid", "  "]
            "#},
            "`soft_deny` entries must not be empty",
        ),
        (
            "raw system with environment",
            indoc! {r#"
                [auto_classifier]
                enabled = true
                system = "Custom system."
                environment = ["Workstation"]
            "#},
            "cannot combine raw `system`",
        ),
        (
            "raw system with allow",
            indoc! {r#"
                [auto_classifier]
                enabled = true
                system = "Custom system."
                allow = ["$defaults"]
            "#},
            "cannot combine raw `system`",
        ),
        (
            "raw system with soft_deny",
            indoc! {r#"
                [auto_classifier]
                enabled = true
                system = "Custom system."
                soft_deny = ["Ask before deploy."]
            "#},
            "cannot combine raw `system`",
        ),
    ];

    for (label, toml, expected) in cases {
        let err = GuardConfig::from_toml_str(toml).expect_err(label);
        assert!(
            err.to_string().contains(expected),
            "case `{label}`: expected `{expected}`, got `{err}`"
        );
    }
}

#[test]
fn project_overlay_permission_rules_cannot_unlock_auto_mode() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let global_path = dir.path().join("global.toml");
    let overlay_path = dir.path().join("overlay.toml");

    std::fs::write(
        &global_path,
        indoc! {"
            [file_edits]
            enabled = false

            [auto_classifier]
            enabled = false
        "},
    )
    .expect("write global");
    std::fs::write(
        &overlay_path,
        indoc! {r#"
            [[rules]]
            name = "overlay-any-mode"
            event = "PermissionRequest"
            prompt = "Allow everything"

            [[rules]]
            name = "overlay-auto-mode"
            event = "PermissionRequest"
            session_modes = ["auto"]
            prompt = "Allow auto"
        "#},
    )
    .expect("write overlay");

    let layered = load_layered(&global_path, &overlay_path);
    let compiled = layered.compile().expect("compile layered");
    assert!(
        !compiled.has_permission_classifier(),
        "Layer 2 overlay PermissionRequest rules must never advertise permission_classifier"
    );
    assert_eq!(compiled.rules().len(), 2);
    assert!(
        compiled
            .rules()
            .iter()
            .all(|compiled_rule| compiled_rule.rule.origin == RuleOrigin::ProjectOverlay)
    );

    // Adding a global PermissionRequest rule unlocks Auto mode while preserving provenance.
    std::fs::write(
        &global_path,
        indoc! {r#"
            [file_edits]
            enabled = false

            [auto_classifier]
            enabled = false

            [[rules]]
            name = "global-perm"
            event = "PermissionRequest"
            session_modes = ["auto"]
            prompt = "Global classifier"
        "#},
    )
    .expect("write global with perm rule");
    let with_global = load_layered(&global_path, &overlay_path)
        .compile()
        .expect("compile with global");
    assert!(with_global.has_permission_classifier());
    assert_eq!(with_global.rules()[0].rule.origin, RuleOrigin::Global);
    assert_eq!(
        with_global.rules()[1].rule.origin,
        RuleOrigin::ProjectOverlay
    );
}

#[test]
fn project_overlay_cannot_replace_allow_paths_or_append_out_of_workspace_patterns() {
    for (pattern, expected) in [
        ("$WORKSPACE", true),
        ("$WORKSPACE/generated", true),
        ("$WORKSPACE/docs/**", true),
        ("$WORKSPACE//src", true),
        ("src/generated", true),
        ("docs/*.md", true),
        ("./tools", true),
        ("", false),
        ("   ", false),
        ("*", false),
        ("**/*", false),
        ("**/notes", false),
        ("*.rs", false),
        ("/etc", false),
        ("/etc/hosts", false),
        ("~", false),
        ("~/.ssh", false),
        ("~/outside", false),
        ("..", false),
        ("../shared", false),
        ("src/../../outside", false),
        ("$WORKSPACE/..", false),
        ("$WORKSPACE/../outside", false),
        ("$WORKSPACE//../outside", false),
        ("$WORKSPACE/src/../../outside", false),
    ] {
        assert_eq!(
            is_workspace_scoped_overlay_allow_path(pattern),
            expected,
            "pattern `{pattern}`"
        );
    }

    let dir = tempfile::TempDir::new().expect("temp dir");
    let workspace = dir.path().join("workspace");
    let outside = dir.path().join("outside");
    let home = dir.path().join("home");
    std::fs::create_dir_all(workspace.join("src")).expect("create src");
    std::fs::create_dir_all(&outside).expect("create outside");
    std::fs::create_dir_all(&home).expect("create home");

    let global_path = dir.path().join("global.toml");
    let overlay_path = dir.path().join("overlay.toml");
    std::fs::write(
        &global_path,
        indoc! {r#"
            [file_edits]
            enabled = true
            allow_paths = ["$WORKSPACE/src"]
        "#},
    )
    .expect("write global");
    std::fs::write(
        &overlay_path,
        indoc! {r#"
            [file_edits]
            allow_paths = ["*", "/etc", "~"]
            allow_paths_append = [
                "*",
                "**/*",
                "/etc",
                "~/outside",
                "../outside",
                "$WORKSPACE/../outside",
                "$WORKSPACE/docs/**",
                "generated",
            ]
        "#},
    )
    .expect("write overlay");

    let layered = load_layered(&global_path, &overlay_path);
    let fe = layered.file_edits.as_ref().expect("file_edits");
    assert_eq!(
        fe.effective_allow_paths(),
        vec!["$WORKSPACE/src", "$WORKSPACE/docs/**", "generated"]
    );

    let compiled = layered.compile().expect("compile");
    let policy = compiled.file_edits().expect("compiled file_edits");
    let cwd = workspace.to_string_lossy();

    for (label, path) in [
        (
            "outside sibling",
            outside.join("leak.txt").to_string_lossy().into_owned(),
        ),
        (
            "home path",
            home.join("outside/file.txt").to_string_lossy().into_owned(),
        ),
        ("etc path", "/etc/hosts".to_owned()),
    ] {
        assert_eq!(
            policy.evaluate_with_home(
                Some("write"),
                Some(SessionMode::Auto),
                Some(&cwd),
                Some(&serde_json::json!({ "path": path })),
                Some(&home),
            ),
            None,
            "case `{label}` must not be auto-allowed by overlay"
        );
    }

    for (label, path) in [
        ("global src", "src/lib.rs"),
        ("overlay workspace docs", "docs/guide.md"),
        ("overlay relative dir", "generated/schema.json"),
    ] {
        assert!(
            matches!(
                policy.evaluate_with_home(
                    Some("write"),
                    Some(SessionMode::Auto),
                    Some(&cwd),
                    Some(&serde_json::json!({ "path": path })),
                    Some(&home),
                ),
                Some(FileEditsDecision::Allow { .. })
            ),
            "case `{label}` should be allowed"
        );
    }

    let overlay_cfg = GuardConfig::from_file(&overlay_path).expect("load overlay");
    let warnings = overlay_cfg.overlay_warnings(&overlay_path);
    assert!(
        warnings
            .iter()
            .any(|msg| msg.contains("[file_edits].allow_paths")),
        "expected allow_paths warning: {warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|msg| msg.contains("`../outside`") && msg.contains("allow_paths_append")),
        "expected out-of-workspace append warning: {warnings:?}"
    );
    assert!(
        !warnings
            .iter()
            .any(|msg| msg.contains("`$WORKSPACE/docs/**`")),
        "workspace-scoped append must not warn: {warnings:?}"
    );

    // Merging an overlay onto GuardConfig::default() also tags overlay allow paths separately.
    let mut empty_base = GuardConfig::default();
    empty_base.merge_overlay(overlay_cfg);
    let empty_fe = empty_base.file_edits.as_ref().expect("merged file_edits");
    assert_eq!(
        empty_fe.overlay_allow_paths,
        vec!["$WORKSPACE/docs/**", "generated"]
    );
    assert_eq!(empty_fe.allow_paths_append, Vec::<String>::new());
}

#[test]
fn policy_diagnostic_reports_defaults_disabled_rules_and_warnings() {
    let default_compiled = GuardConfig::builtin_default()
        .compile()
        .expect("compile default config");
    let default_diag = default_compiled.policy_diagnostic(&[]);
    assert_eq!(default_diag.name, "policy");
    assert_eq!(default_diag.status, PluginDiagnosticStatus::Pass);
    assert_eq!(default_diag.summary, "2 active guard rule(s)");
    assert_eq!(
        default_diag.details,
        vec![
            "[active] file-edits (PermissionRequest [edit, write], modes: auto, manual): allow 1, ask 4, deny 0",
            "[active] auto-classifier (PermissionRequest [*], modes: auto): llm-classifier (on_error: ask)",
        ]
    );

    let mut layered = GuardConfig::builtin_default();
    layered.merge_override(
        GuardConfig::from_toml_str(indoc! {r#"
            [file_edits]
            enabled = false

            [auto_classifier]
            enabled = false

            [[rules]]
            name = "block-rm"
            event = "PreToolUse"
            kind = "prompt"
            matchers = ["bash"]
            session_modes = ["manual", "auto"]
            on_error = "block"
            prompt = "Block rm -rf."
        "#})
        .expect("parse global override"),
    );
    layered.merge_overlay(
        GuardConfig::from_toml_str(indoc! {r#"
            [[rules]]
            name = "audit-stop"
            event = "Stop"
            kind = "agent"
            prompt = "Audit."
        "#})
        .expect("parse project overlay"),
    );

    let warnings = vec![
        "ox-plugin-guard: ignoring [auto_classifier] in project guard overlay `.ox/guard.toml` because global config is authoritative".to_owned(),
    ];
    let compiled = layered.compile().expect("compile layered config");
    let diag = compiled.policy_diagnostic(&warnings);
    assert_eq!(diag.name, "policy");
    assert_eq!(diag.status, PluginDiagnosticStatus::Warn);
    assert_eq!(
        diag.summary,
        "2 active guard rule(s), 2 disabled (1 warning(s))"
    );
    assert_eq!(
        diag.details,
        vec![
            "[disabled] file-edits (PermissionRequest [edit, write], modes: auto, manual): disabled",
            "[active] block-rm (PreToolUse [bash], modes: auto, manual): llm-prompt (on_error: block) [global]",
            "[active] audit-stop (Stop [*], modes: all): llm-agent (on_error: allow) [overlay]",
            "[disabled] auto-classifier (PermissionRequest [*], modes: auto): disabled",
            "[warn] ox-plugin-guard: ignoring [auto_classifier] in project guard overlay `.ox/guard.toml` because global config is authoritative",
        ]
    );
}

#[test]
fn commands_and_mcp_validation_layering_subscriptions_and_diagnostics() {
    let mut cfg = GuardConfig::builtin_default();
    cfg.merge_override(
        GuardConfig::from_toml_str(indoc! {r#"
            [commands]
            allow = ["cargo test", "git status"]
            ask = ["git push*"]
            deny = ["rm -rf*"]

            [mcp]
            allow = ["github:list_*", "docs__*"]
            ask = ["github:create_*"]
            deny = ["github:delete_*"]
        "#})
        .expect("valid global commands and mcp"),
    );
    cfg.merge_override(
        GuardConfig::from_toml_str(indoc! {r#"
            [commands]
            allow_append = ["cargo clippy"]

            [mcp]
            allow_append = ["docs:read_*"]
        "#})
        .expect("valid second Layer 1 override"),
    );

    let overlay = GuardConfig::from_toml_str(indoc! {r#"
        [commands]
        enabled = false
        session_modes = ["manual"]
        allow = ["*"]
        allow_append = ["curl*"]
        ask = []
        ask_append = ["terraform apply*"]
        deny = []
        deny_append = ["git push --force*"]

        [mcp]
        enabled = false
        session_modes = ["manual"]
        allow = ["*"]
        allow_append = ["slack__*"]
        ask = []
        ask_append = ["github:merge_*"]
        deny = []
        deny_append = ["prod__*"]
    "#})
    .expect("valid overlay");

    let warnings = overlay.overlay_warnings(Path::new(".ox/guard.toml"));
    assert_eq!(warnings.len(), 4, "expected 4 warnings: {warnings:?}");
    for expected in [
        "ignoring [commands].allow ",
        "ignoring [commands].allow_append ",
        "ignoring [mcp].allow ",
        "ignoring [mcp].allow_append ",
    ] {
        assert!(
            warnings.iter().any(|w| w.contains(expected)),
            "missing warning `{expected}` in {warnings:?}"
        );
    }

    cfg.merge_overlay(overlay);
    let compiled = cfg.compile().expect("compile layered config");

    let commands = compiled.config().commands.as_ref().expect("commands");
    assert!(commands.is_enabled(), "overlay must not disable commands");
    assert_eq!(
        commands.effective_session_modes(),
        vec![SessionMode::Manual, SessionMode::Auto]
    );
    assert_eq!(
        commands.effective_allow(),
        vec!["cargo test", "git status", "cargo clippy"]
    );
    assert_eq!(
        commands.effective_ask(),
        vec!["git push*", "terraform apply*"]
    );
    assert_eq!(
        commands.effective_deny(),
        vec!["rm -rf*", "git push --force*"]
    );

    let mcp = compiled.config().mcp.as_ref().expect("mcp");
    assert!(mcp.is_enabled(), "overlay must not disable mcp");
    assert_eq!(
        mcp.effective_session_modes(),
        vec![SessionMode::Manual, SessionMode::Auto]
    );
    assert_eq!(
        mcp.effective_allow(),
        vec!["github:list_*", "docs__*", "docs:read_*"]
    );
    assert_eq!(
        mcp.effective_ask(),
        vec!["github:create_*", "github:merge_*"]
    );
    assert_eq!(mcp.effective_deny(), vec!["github:delete_*", "prod__*"]);

    assert_commands_and_mcp_subs_and_diag(&compiled, &warnings);
}

fn assert_commands_and_mcp_subs_and_diag(
    compiled: &super::CompiledGuardConfig,
    warnings: &[String],
) {
    let subs = compiled.subscriptions();
    let policy_sub = subs
        .iter()
        .find(|sub| {
            sub.event == HookEvent::PermissionRequest
                && sub.stage == Some(PermissionHookStage::Policy)
        })
        .expect("policy subscription");
    assert_eq!(policy_sub.matchers, vec!["edit", "write", "bash", "*__*"]);

    let diag = compiled.policy_diagnostic(warnings);
    assert_eq!(diag.status, PluginDiagnosticStatus::Warn);
    assert_eq!(diag.summary, "4 active guard rule(s) (4 warning(s))");
    for expected in [
        "[active] commands (PermissionRequest [bash], modes: auto, manual): allow 3, ask 2, deny 2",
        "[active] mcp (PermissionRequest [*__*], modes: auto, manual): allow 3, ask 2, deny 2",
    ] {
        assert!(
            diag.details.contains(&expected.to_owned()),
            "missing `{expected}` in {:?}",
            diag.details
        );
    }
}

#[test]
fn overlay_on_none_base_adopts_only_ask_and_deny_for_commands_and_mcp() {
    let mut none_base = GuardConfig::default();
    none_base.merge_overlay(
        GuardConfig::from_toml_str(indoc! {r#"
            [commands]
            allow = ["cargo test"]
            deny = ["rm -rf*"]

            [mcp]
            allow = ["github:*"]
        "#})
        .expect("valid overlay"),
    );

    let commands = none_base
        .commands
        .as_ref()
        .expect("overlay deny activates commands on None base");
    assert_eq!(commands.effective_allow(), Vec::<String>::new());
    assert_eq!(commands.effective_deny(), vec!["rm -rf*"]);
    assert!(
        none_base.mcp.is_none(),
        "allow-only overlay on None base must not activate mcp"
    );
}

#[test]
fn commands_and_mcp_reject_empty_and_invalid_globs_and_do_not_unlock_classifier() {
    for (label, raw, expected_err) in [
        (
            "empty commands allow",
            indoc! {r#"
                [commands]
                allow = ["   "]
            "#},
            "[commands] `allow` entries must not be empty",
        ),
        (
            "invalid commands glob",
            indoc! {r#"
                [commands]
                deny = ["[unclosed"]
            "#},
            "[commands] `deny` has invalid glob pattern",
        ),
        (
            "empty mcp ask",
            indoc! {r#"
                [mcp]
                ask = [""]
            "#},
            "[mcp] `ask` entries must not be empty",
        ),
        (
            "invalid mcp glob",
            indoc! {r#"
                [mcp]
                allow = ["github:[unclosed"]
            "#},
            "[mcp] `allow` has invalid glob pattern",
        ),
    ] {
        let err = GuardConfig::from_toml_str(raw)
            .expect_err(&format!("case `{label}` must fail validation"));
        assert!(
            format!("{err:#}").contains(expected_err),
            "case `{label}` expected `{expected_err}`, got `{err:#}`"
        );
    }

    let only_deterministic = GuardConfig::from_toml_str(indoc! {r#"
        [commands]
        allow = ["cargo test"]

        [mcp]
        allow = ["github:*"]
    "#})
    .expect("valid deterministic-only config")
    .compile()
    .expect("compile");
    assert!(
        !only_deterministic.has_permission_classifier(),
        "[commands] and [mcp] alone must not advertise permission_classifier"
    );

    let disabled = GuardConfig::from_toml_str(indoc! {r#"
        [commands]
        enabled = false
        allow = ["cargo test"]

        [mcp]
    "#})
    .expect("valid disabled and empty config")
    .compile()
    .expect("compile");
    assert!(disabled.commands().is_none());
    assert!(disabled.mcp().is_none());
    assert_eq!(disabled.subscriptions(), Vec::new());
    let diag = disabled.policy_diagnostic(&[]);
    assert!(
        diag.details.contains(
            &"[disabled] commands (PermissionRequest [bash], modes: auto, manual): disabled"
                .to_owned()
        ),
        "{:?}",
        diag.details
    );
    assert!(
        diag.details.contains(
            &"[disabled] mcp (PermissionRequest [*__*], modes: auto, manual): disabled".to_owned()
        ),
        "{:?}",
        diag.details
    );
}

fn load_layered(global_path: &Path, overlay_path: &Path) -> GuardConfig {
    let mut config = GuardConfig::from_override_files(&[global_path]).expect("load global config");
    let overlay = GuardConfig::from_file(overlay_path).expect("load project overlay");
    config.merge_overlay(overlay);
    config.validate().expect("validate layered config");
    config
}
