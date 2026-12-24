use std::sync::Arc;

use ox_core::plugin::{HostCallback, PluginManifest};
use ox_core::prompt::PromptSection;
use ox_core::test_support::{ScriptedPlugin, ScriptedReply};
use ox_core::trust::TrustDecision;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::test_callback;
use crate::workspace::plugins::{collect_plugin_prompt_sections, shutdown_plugins};
use crate::workspace::prompt::{
    SystemPromptInputs, build_system_prompt_and_refresher, discover_skills,
};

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
    let untrusted_sections =
        collect_plugin_prompt_sections(&clients, dir.path(), TrustDecision::Untrusted).await;
    assert_eq!(
        untrusted_sections,
        vec![
            PromptSection::new("dyn_sec", "Untrusted dynamic plugin section"),
            PromptSection::new("static_sec", "Manifest fallback section"),
        ]
    );

    let trusted_sections =
        collect_plugin_prompt_sections(&clients, dir.path(), TrustDecision::Allowed).await;
    assert_eq!(
        trusted_sections,
        vec![
            PromptSection::new("dyn_sec", "Dynamic plugin section"),
            PromptSection::new("static_sec", "Manifest fallback section"),
        ]
    );

    shutdown_plugins(&clients).await;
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
    let skills = discover_skills(dir.path(), TrustDecision::Untrusted, None, &[]);
    let (untrusted_prompt, _, _) = build_system_prompt_and_refresher(SystemPromptInputs {
        workdir: dir.path().to_path_buf(),
        trust: TrustDecision::Untrusted,
        model: None,
        instruction_files: Vec::new(),
        explicit_system: None,
        skills: Arc::clone(&skills),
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
        skills,
        plugin_sections: sections,
        prompt_dirs: Vec::new(),
    });
    let trusted_prompt = trusted_prompt.expect("non-empty prompt");
    assert!(trusted_prompt.contains("Workspace override"));
    assert!(!trusted_prompt.contains("Dynamic plugin section"));
    assert!(trusted_prompt.contains("Manifest fallback section"));
}
