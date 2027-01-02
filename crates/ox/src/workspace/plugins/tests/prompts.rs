use std::sync::Arc;
use std::time::Duration;

use ox_core::plugin::{HostCallback, PluginClient, PluginManifest};
use ox_core::prompt::PromptSection;
use ox_core::test_support::{ScriptedPlugin, ScriptedReply};
use ox_core::trust::TrustDecision;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Barrier;

use super::super::{
    collect_plugin_prompt_sections, collect_plugin_prompt_sections_by_plugin,
    flatten_plugin_prompt_sections, shutdown_plugins,
};
use super::test_callback;
use crate::workspace::prompt::{SystemPromptInputs, build_system_prompt_and_refresher};

#[tokio::test]
async fn collect_plugin_prompt_sections_forwards_cwd_trust_and_falls_back_to_manifest() {
    let dir = TempDir::new().expect("create temp dir");
    let expected_cwd = dir.path().to_str().expect("utf8 temp dir").to_owned();
    let callback: Arc<dyn HostCallback> = test_callback(dir.path());

    let dyn_client = Arc::new(
        ScriptedPlugin::new(PluginManifest::new("dyn", "0.1.0"))
            .with_callback(Arc::clone(&callback))
            .on_request("prompt/sections", move |params| {
                assert_eq!(
                    params.get("cwd").and_then(Value::as_str),
                    Some(expected_cwd.as_str())
                );
                let content = match params.get("trusted").and_then(Value::as_bool) {
                    Some(true) => "Dynamic plugin section",
                    Some(false) => "Untrusted dynamic plugin section",
                    None => panic!("expected trusted bool in prompt/sections params"),
                };
                ScriptedReply::Result(json!({
                    "sections": [{ "name": "dyn_sec", "content": content }],
                }))
            })
            .connect()
            .await
            .expect("connect dyn plugin"),
    );

    let static_client = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            prompt_sections: vec![PromptSection::new(
                "static_sec",
                "Manifest fallback section",
            )],
            ..PluginManifest::new("static", "0.1.0")
        })
        .with_callback(callback)
        .connect()
        .await
        .expect("connect static plugin"),
    );

    let clients = vec![dyn_client, static_client];
    let (untrusted_sections, _) =
        collect_plugin_prompt_sections(&clients, dir.path(), TrustDecision::Untrusted, &[]).await;
    assert_eq!(
        untrusted_sections,
        vec![
            PromptSection::new("dyn_sec", "Untrusted dynamic plugin section"),
            PromptSection::new("static_sec", "Manifest fallback section"),
        ]
    );

    let (trusted_sections, _) =
        collect_plugin_prompt_sections(&clients, dir.path(), TrustDecision::Allowed, &[]).await;
    assert_eq!(
        trusted_sections,
        vec![
            PromptSection::new("dyn_sec", "Dynamic plugin section"),
            PromptSection::new("static_sec", "Manifest fallback section"),
        ]
    );

    shutdown_plugins(&clients).await;
}

#[tokio::test]
async fn collect_plugin_prompt_sections_preserves_all_entries_for_duplicate_manifest_names() {
    let dir = TempDir::new().expect("create temp dir");
    let callback: Arc<dyn HostCallback> = test_callback(dir.path());

    let first = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            prompt_sections: vec![PromptSection::new("first_sec", "First plugin")],
            ..PluginManifest::new("dup", "0.1.0")
        })
        .with_callback(Arc::clone(&callback))
        .connect()
        .await
        .expect("connect first dup plugin"),
    );
    let second = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            prompt_sections: vec![PromptSection::new("second_sec", "Second plugin")],
            ..PluginManifest::new("dup", "0.1.0")
        })
        .with_callback(callback)
        .connect()
        .await
        .expect("connect second dup plugin"),
    );

    let clients = vec![first, second];
    let (sections, _) =
        collect_plugin_prompt_sections(&clients, dir.path(), TrustDecision::Allowed, &[]).await;
    assert_eq!(
        sections,
        vec![
            PromptSection::new("first_sec", "First plugin"),
            PromptSection::new("second_sec", "Second plugin"),
        ]
    );

    shutdown_plugins(&clients).await;
}

#[tokio::test]
async fn collect_plugin_prompt_sections_by_plugin_queries_concurrently_and_preserves_config_order()
{
    let dir = TempDir::new().expect("create temp dir");
    let callback: Arc<dyn HostCallback> = test_callback(dir.path());
    let barrier = Arc::new(Barrier::new(2));

    let zeta_client = connect_barrier_prompt_plugin(
        "zeta",
        "zeta_sec",
        "From zeta",
        Arc::clone(&callback),
        Arc::clone(&barrier),
    )
    .await;
    let alpha_client =
        connect_barrier_prompt_plugin("alpha", "alpha_sec", "From alpha", callback, barrier).await;

    let clients = vec![zeta_client, alpha_client];
    let (by_plugin, _) = tokio::time::timeout(
        Duration::from_secs(5),
        collect_plugin_prompt_sections_by_plugin(&clients, dir.path(), TrustDecision::Allowed, &[]),
    )
    .await
    .expect("prompt section queries should run concurrently");

    assert_eq!(
        by_plugin.get("zeta"),
        Some(&vec![PromptSection::new("zeta_sec", "From zeta")])
    );
    assert_eq!(
        by_plugin.get("alpha"),
        Some(&vec![PromptSection::new("alpha_sec", "From alpha")])
    );
    assert_eq!(
        flatten_plugin_prompt_sections(&clients, &by_plugin),
        vec![
            PromptSection::new("zeta_sec", "From zeta"),
            PromptSection::new("alpha_sec", "From alpha"),
        ]
    );

    shutdown_plugins(&clients).await;
}

async fn connect_barrier_prompt_plugin(
    name: &'static str,
    section_name: &'static str,
    section_content: &'static str,
    callback: Arc<dyn HostCallback>,
    barrier: Arc<Barrier>,
) -> Arc<PluginClient> {
    Arc::new(
        ScriptedPlugin::from_peer(
            Value::Null,
            Some(Duration::from_secs(30)),
            callback,
            move |mut peer| async move {
                let manifest = PluginManifest::new(name, "0.1.0");
                while let Some(msg) = peer.read_message().await {
                    let Some(method) = msg.get("method").and_then(Value::as_str) else {
                        continue;
                    };
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    match method {
                        "initialize" => {
                            peer.respond_ok(
                                &id,
                                serde_json::to_value(&manifest).expect("serialize manifest"),
                            )
                            .await;
                        }
                        "prompt/sections" => {
                            _ = barrier.wait().await;
                            peer.respond_ok(
                                &id,
                                json!({
                                    "sections": [{
                                        "name": section_name,
                                        "content": section_content,
                                    }],
                                }),
                            )
                            .await;
                        }
                        "shutdown" => {
                            peer.respond_ok(&id, json!({})).await;
                            break;
                        }
                        _ => {}
                    }
                }
            },
        )
        .await
        .expect("connect barrier prompt plugin"),
    )
}

#[test]
fn build_system_prompt_gates_workspace_plugin_section_overrides_on_trust() {
    let dir = TempDir::new().expect("create temp dir");
    let prompts_dir = dir.path().join(".ox").join("prompts");
    std::fs::create_dir_all(&prompts_dir).expect("create prompts dir");
    std::fs::write(prompts_dir.join("dyn_sec.md"), "Workspace override").expect("write override");

    let sections = vec![
        PromptSection::new("dyn_sec", "Dynamic plugin section"),
        PromptSection::new("static_sec", "Manifest fallback section"),
    ];
    let (untrusted_prompt, _, _) = build_system_prompt_and_refresher(SystemPromptInputs {
        workdir: dir.path().to_path_buf(),
        trust: TrustDecision::Untrusted,
        model: None,
        instruction_files: Vec::new(),
        explicit_system: None,
        profile_system: None,
        allowed_sections: None,
        excluded_sections: Vec::new(),
        plugin_sections: sections.clone(),
        prompt_dirs: Vec::new(),
    });
    let untrusted_prompt = untrusted_prompt.expect("non-empty prompt");
    assert!(untrusted_prompt.contains("Dynamic plugin section"));
    assert!(untrusted_prompt.contains("Manifest fallback section"));
    assert!(!untrusted_prompt.contains("Workspace override"));

    let (trusted_prompt, _, _) = build_system_prompt_and_refresher(SystemPromptInputs {
        workdir: dir.path().to_path_buf(),
        trust: TrustDecision::Allowed,
        model: None,
        instruction_files: Vec::new(),
        explicit_system: None,
        profile_system: None,
        allowed_sections: None,
        excluded_sections: Vec::new(),
        plugin_sections: sections,
        prompt_dirs: Vec::new(),
    });
    let trusted_prompt = trusted_prompt.expect("non-empty prompt");
    assert!(trusted_prompt.contains("Workspace override"));
    assert!(!trusted_prompt.contains("Dynamic plugin section"));
    assert!(trusted_prompt.contains("Manifest fallback section"));
}
