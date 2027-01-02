use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crossterm::event::KeyCode;
use ox_core::plugin::{METHOD_PROMPT_SUGGEST, PluginCapabilities, PluginClient, PluginManifest};
use ox_core::test_support::{ScriptedPlugin, ScriptedReply};
use ox_jsonrpc::RpcError;
use ratatui::backend::TestBackend;
use serde_json::{Value, json};

use super::super::events::{flush_prompt_suggest_debounce, handle_background_event};
use super::super::state::{BackgroundEvent, LoopState};
use super::TestHost;
use crate::app::SessionTarget;
use crate::test_support::{key, test_app};

#[tokio::test]
async fn prompt_suggest_upgrades_local_ghost_and_discards_stale_or_cross_session() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let plugin = connect_suggest_plugin("suggest-plugin", true, move |params| {
        calls_ref.fetch_add(1, Ordering::SeqCst);
        assert_eq!(params.get("draft").and_then(Value::as_str), Some("cargo "));
        assert_eq!(params.get("cursor").and_then(Value::as_u64), Some(6));
        assert_eq!(
            params.get("cwd").and_then(Value::as_str),
            Some("/home/u/src/app")
        );
        assert_eq!(
            params.get("session_id").and_then(Value::as_str),
            Some("session-7")
        );
        ScriptedReply::Result(json!({ "suggestion": "cargo test --all-targets --locked" }))
    })
    .await;

    let mut app = test_app()
        .with_cwd("/home/u/src/app")
        .with_plugins(vec![plugin]);
    app.set_session_id("session-7");
    app.push_history_entry("cargo test --lib");
    let mut host: TestHost<'_, TestBackend> = TestHost::default();
    let mut state = LoopState::new((80, 24), &mut app, &host);

    for ch in "cargo ".chars() {
        app.handle_key(key(ch));
    }
    assert_eq!(app.ghost_suffix(), Some("test --lib"));

    let seq_for_cargo = app.draft_seq();
    state.prompt_suggest.sync(&app);
    assert!(state.prompt_suggest.debounce_deadline().is_some());

    flush_prompt_suggest_debounce(&app, &mut state);
    let event = tokio::time::timeout(Duration::from_secs(2), state.background_rx.recv())
        .await
        .expect("prompt/suggest response before timeout")
        .expect("background event");

    // Stale draft_seq response is discarded and leaves local ghost intact.
    handle_background_event(
        BackgroundEvent::PromptSuggest {
            target: SessionTarget::Root,
            draft_seq: seq_for_cargo.saturating_sub(1),
            suggestion: Some("stale suffix".into()),
        },
        &mut app,
        &mut state,
        &mut host,
    )
    .await;
    assert_eq!(app.ghost_suffix(), Some("test --lib"));

    // Response stamped for a different SessionTarget is discarded even with matching draft_seq.
    handle_background_event(
        BackgroundEvent::PromptSuggest {
            target: SessionTarget::Subagent("worker".into()),
            draft_seq: seq_for_cargo,
            suggestion: Some("wrong session".into()),
        },
        &mut app,
        &mut state,
        &mut host,
    )
    .await;
    assert_eq!(app.ghost_suffix(), Some("test --lib"));

    // Matching response upgrades the local history ghost text and strips the repeated draft prefix.
    handle_background_event(event, &mut app, &mut state, &mut host).await;
    assert_eq!(app.ghost_suffix(), Some("test --all-targets --locked"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Esc dismisses ghost text and prevents sync from scheduling a fresh RPC for the same draft.
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.ghost_suffix(), None);
    state.prompt_suggest.sync(&app);
    assert!(state.prompt_suggest.debounce_deadline().is_none());

    // Editing advances draft_seq so any late response stamped with seq_for_cargo is discarded.
    app.handle_key(key('x'));
    assert_eq!(app.ghost_suffix(), None);
    handle_background_event(
        BackgroundEvent::PromptSuggest {
            target: SessionTarget::Root,
            draft_seq: seq_for_cargo,
            suggestion: Some("late suffix".into()),
        },
        &mut app,
        &mut state,
        &mut host,
    )
    .await;
    assert_eq!(app.ghost_suffix(), None);
}

#[tokio::test]
async fn prompt_suggest_preserves_local_ghost_on_rpc_error_and_none() {
    for (label, is_error) in [("rpc error", true), ("null suggestion", false)] {
        let plugin = connect_suggest_plugin("err-plugin", true, move |_| {
            if is_error {
                ScriptedReply::Error(RpcError::new(-32603, "backend unavailable"))
            } else {
                ScriptedReply::Result(json!({ "suggestion": null }))
            }
        })
        .await;

        let mut app = test_app().with_plugins(vec![plugin]);
        app.push_history_entry("cargo check --all");
        let mut host: TestHost<'_, TestBackend> = TestHost::default();
        let mut state = LoopState::new((80, 24), &mut app, &host);

        for ch in "cargo ".chars() {
            app.handle_key(key(ch));
        }
        assert_eq!(app.ghost_suffix(), Some("check --all"), "{label}");

        state.prompt_suggest.sync(&app);
        flush_prompt_suggest_debounce(&app, &mut state);
        let event = tokio::time::timeout(Duration::from_secs(2), state.background_rx.recv())
            .await
            .expect("prompt/suggest fallback before timeout")
            .expect("background event");
        handle_background_event(event, &mut app, &mut state, &mut host).await;

        assert_eq!(app.ghost_suffix(), Some("check --all"), "{label}");
    }
}

#[tokio::test]
async fn prompt_suggest_respects_capability_ignore_space_shell_prefix_and_ineligibility() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let plain_plugin = connect_suggest_plugin("plain-plugin", false, move |_| {
        calls_ref.fetch_add(1, Ordering::SeqCst);
        ScriptedReply::Result(json!({ "suggestion": "unexpected" }))
    })
    .await;

    let mut plain_app = test_app().with_plugins(vec![plain_plugin]);
    let host: TestHost<'_, TestBackend> = TestHost::default();
    let mut plain_state = LoopState::new((80, 24), &mut plain_app, &host);
    plain_app.handle_key(key('c'));
    plain_state.prompt_suggest.sync(&plain_app);
    assert!(plain_state.prompt_suggest.debounce_deadline().is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let suggest_plugin = connect_suggest_plugin("suggest-plugin", true, |_| {
        ScriptedReply::Result(json!({ "suggestion": "test" }))
    })
    .await;
    let mut app = test_app().with_plugins(vec![suggest_plugin]);
    let mut state = LoopState::new((80, 24), &mut app, &host);

    // Leading space respects ignore_space (true by default) and skips scheduling.
    for ch in " secret".chars() {
        app.handle_key(key(ch));
    }
    state.prompt_suggest.sync(&app);
    assert!(state.prompt_suggest.debounce_deadline().is_none());

    // Empty shell prefix (`!`) is ineligible for ghost text.
    app.set_input(String::new());
    app.handle_key(key('!'));
    state.prompt_suggest.sync(&app);
    assert!(state.prompt_suggest.debounce_deadline().is_none());

    // Moving cursor away from EOL cancels a pending debounce deadline.
    app.set_input(String::new());
    for ch in "cargo ".chars() {
        app.handle_key(key(ch));
    }
    state.prompt_suggest.sync(&app);
    assert!(state.prompt_suggest.debounce_deadline().is_some());

    app.handle_key(key(KeyCode::Left));
    state.prompt_suggest.sync(&app);
    assert!(state.prompt_suggest.debounce_deadline().is_none());
}

async fn connect_suggest_plugin<F>(
    name: &str,
    prompt_suggest: bool,
    handler: F,
) -> Arc<PluginClient>
where
    F: Fn(Value) -> ScriptedReply + Send + Sync + 'static,
{
    let mut manifest = PluginManifest::new(name, "0.1.0");
    manifest.capabilities = PluginCapabilities {
        prompt_suggest,
        ..PluginCapabilities::default()
    };
    Arc::new(
        ScriptedPlugin::new(manifest)
            .on_request(METHOD_PROMPT_SUGGEST, handler)
            .connect()
            .await
            .expect("connect scripted prompt_suggest plugin"),
    )
}
