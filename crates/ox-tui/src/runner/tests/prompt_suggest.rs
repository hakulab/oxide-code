use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ox_core::plugin::{
    METHOD_PROMPT_SUGGEST, NoopHostCallback, PluginCapabilities, PluginClient, PluginManifest,
};
use ox_jsonrpc::{DispatchAction, Response, RpcError, serve_ndjson};
use ratatui::backend::TestBackend;
use serde_json::json;
use tokio::io::duplex;

use super::super::events::{flush_prompt_suggest_debounce, handle_background_event};
use super::super::state::{BackgroundEvent, LoopState};
use super::TestHost;
use crate::test_support::{key, test_app};

#[tokio::test]
async fn prompt_suggest_skips_when_no_plugin_advertises_capability() {
    let calls = Arc::new(AtomicUsize::new(0));
    let plugin = mock_prompt_suggest_plugin("plain-plugin", false, Arc::clone(&calls), None).await;

    let mut app = test_app().with_plugins(vec![plugin]);
    let host: TestHost<'_, TestBackend> = TestHost::default();
    let mut state = LoopState::new((80, 24), &mut app, &host);

    app.handle_key(key('c'));
    state.prompt_suggest.sync(&app);

    assert!(state.prompt_suggest.debounce_deadline().is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn prompt_suggest_upgrades_local_ghost_and_discards_stale_draft_seq() {
    let calls = Arc::new(AtomicUsize::new(0));
    let plugin = mock_prompt_suggest_plugin(
        "suggest-plugin",
        true,
        Arc::clone(&calls),
        Some("cargo test --all-targets --locked".into()),
    )
    .await;

    let mut app = test_app().with_plugins(vec![plugin]);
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

    // Stale response with an older draft_seq is discarded and leaves local ghost intact.
    handle_background_event(
        BackgroundEvent::PromptSuggest {
            draft_seq: seq_for_cargo.saturating_sub(1),
            suggestion: Some("stale suffix".into()),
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

    // Editing advances draft_seq so any late response stamped with seq_for_cargo is discarded.
    app.handle_key(key('x'));
    assert_eq!(app.ghost_suffix(), None);
    handle_background_event(
        BackgroundEvent::PromptSuggest {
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

async fn mock_prompt_suggest_plugin(
    name: &str,
    prompt_suggest: bool,
    calls: Arc<AtomicUsize>,
    suggestion: Option<String>,
) -> Arc<PluginClient> {
    let (host_read, plugin_write) = duplex(8192);
    let (plugin_read, host_write) = duplex(8192);

    let mut manifest = PluginManifest::new(name, "0.1.0");
    manifest.capabilities = PluginCapabilities {
        prompt_suggest,
        ..PluginCapabilities::default()
    };

    tokio::spawn(async move {
        _ = serve_ndjson(plugin_read, plugin_write, async move |req| {
            match req.method.as_str() {
                "initialize" => DispatchAction::Reply(Response::ok_serialize(req.id, &manifest)),
                METHOD_PROMPT_SUGGEST => {
                    calls.fetch_add(1, Ordering::SeqCst);
                    DispatchAction::Reply(Response::ok(req.id, json!({ "suggestion": suggestion })))
                }
                "shutdown" => DispatchAction::Shutdown(Response::ok(req.id, json!({}))),
                other => {
                    DispatchAction::Reply(Response::err(req.id, RpcError::method_not_found(other)))
                }
            }
        })
        .await;
    });

    Arc::new(
        PluginClient::from_io(
            host_read,
            host_write,
            json!({}),
            Duration::from_secs(5),
            Arc::new(NoopHostCallback),
        )
        .await
        .expect("connect mock prompt_suggest plugin"),
    )
}
