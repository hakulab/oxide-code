//! NDJSON-RPC 2.0 stdio server loop and RPC handlers for `ox-plugin-skills`.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use indoc::indoc;
use ox_jsonrpc::{
    DispatchAction, IncomingRequest, Response, RpcError, parse_optional_params, parse_params,
    serve_ndjson,
};
use ox_protocol::display::{
    DisplayBlock, MAX_DISPLAY_BYTES, MAX_DISPLAY_LINES, ToolDisplay, truncate_display_text,
};
use ox_protocol::plugin::{
    CommandInvokeParams, CommandListResult, HookErrorPolicy, HookEvent, HookInput,
    HookSpecificOutput, InitializeParams, PluginCapabilities, PluginCommand, PluginCommandOutput,
    PluginCommandOutputMode, PluginHookResult, PluginHookSubscription, PluginManifest,
    PluginServiceState, PluginServiceStatus, PromptSection, PromptSectionsParams,
    PromptSectionsResult, ToolCallParams, ToolCallResult, ToolDefinition,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::compaction::format_preserved_skills_block;
use crate::config::SkillsConfig;
use crate::inline::collect_inline_skill_blocks;
use crate::registry::{
    LOAD_SKILL_TOOL_NAME, SKILL_TAG_PREFIX, SkillActivation, SkillDiscovery, SkillError,
    SkillRegistry, collect_skill_roots, format_skill_block, format_skill_prompt, skill_tag,
    tag_matches_skill,
};

const PLUGIN_NAME: &str = "skills";
const LIST_COMMAND_CANDIDATES: &[&str] = &["skills", "list", "list-skills"];

#[derive(Default)]
struct PluginState {
    config: SkillsConfig,
    cache: HashMap<(PathBuf, bool), SkillDiscovery>,
}

impl PluginState {
    fn discovery_for(
        &mut self,
        params_cwd: Option<&Path>,
        params_trusted: Option<bool>,
    ) -> &SkillDiscovery {
        let cwd = self.config.resolve_cwd(params_cwd);
        let trusted = self.config.is_trusted(params_trusted);
        let key = (cwd.clone(), trusted);
        self.cache.entry(key).or_insert_with(|| {
            let roots = collect_skill_roots(
                &cwd,
                trusted,
                self.config.user_skills_dir.as_deref(),
                &self.config.package_skill_dirs,
                self.config.include_global_roots(),
            );
            SkillRegistry::discover_with_diagnostics(&roots)
        })
    }

    fn list_command_name(registry: &SkillRegistry) -> Option<&'static str> {
        LIST_COMMAND_CANDIDATES
            .iter()
            .copied()
            .find(|&candidate| registry.get(candidate).is_none())
    }

    fn build_commands(config: &SkillsConfig, registry: &SkillRegistry) -> Vec<PluginCommand> {
        let inline_trigger = config.inline_trigger_string();
        let mut commands = Vec::with_capacity(registry.user_invocable().len() + 1);
        if let Some(list_cmd_name) = Self::list_command_name(registry) {
            commands.push(PluginCommand {
                name: list_cmd_name.to_owned(),
                description: "List discovered skills and activation modes".to_owned(),
                default_keybinding: None,
                arguments: Vec::new(),
                inline_trigger: None,
            });
        }
        for skill in registry.user_invocable() {
            commands.push(PluginCommand {
                name: skill.name.clone(),
                description: skill.description.clone(),
                default_keybinding: None,
                arguments: Vec::new(),
                inline_trigger: inline_trigger.clone(),
            });
        }
        commands
    }

    fn build_manifest(&mut self) -> PluginManifest {
        let config = self.config.clone();
        let discovery = self.discovery_for(None, None);
        let registry = &discovery.registry;
        let diagnostics = &discovery.diagnostics;

        let mut hooks = vec![
            PluginHookSubscription {
                event: HookEvent::UserPromptSubmit,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            },
            PluginHookSubscription {
                event: HookEvent::PreCompact,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            },
        ];
        if registry.has_tool_matchers() {
            hooks.push(PluginHookSubscription {
                event: HookEvent::PostToolUse,
                matchers: Vec::new(),
                on_error: HookErrorPolicy::Allow,
                stage: None,
            });
        }

        let service_status = if diagnostics.is_empty() {
            PluginServiceStatus {
                name: PLUGIN_NAME.to_owned(),
                state: PluginServiceState::Ready,
                summary: Some(format!("{} skill(s) discovered", registry.len())),
                error: None,
            }
        } else {
            PluginServiceStatus {
                name: PLUGIN_NAME.to_owned(),
                state: PluginServiceState::Degraded,
                summary: Some(format!(
                    "{} skill(s) discovered with {} error(s)",
                    registry.len(),
                    diagnostics.len()
                )),
                error: Some(
                    diagnostics
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
            }
        };

        PluginManifest {
            capabilities: PluginCapabilities {
                dynamic_commands: true,
                dynamic_prompt_sections: true,
                ..PluginCapabilities::default()
            },
            tools: vec![load_skill_tool_definition()],
            commands: Self::build_commands(&config, registry),
            hooks,
            services: vec![service_status],
            ..PluginManifest::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION"))
        }
    }
}

/// Serves sequential NDJSON-RPC 2.0 plugin requests from `reader` and writes responses to `writer`.
pub async fn serve<R, W>(reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut state = PluginState::default();

    serve_ndjson(reader, writer, async move |req| {
        let IncomingRequest { id, method, params } = req;

        match method.as_str() {
            "initialize" => match handle_initialize(params, &mut state) {
                Ok(manifest) => DispatchAction::Reply(Response::ok_serialize(id, &manifest)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "prompt/sections" => match handle_prompt_sections(params, &mut state) {
                Ok(result) => DispatchAction::Reply(Response::ok_serialize(id, &result)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "tool/call" => match handle_tool_call(params, &mut state) {
                Ok(result) => DispatchAction::Reply(Response::ok_serialize(id, &result)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "hook/invoke" => match handle_hook_invoke(params, &mut state) {
                Ok(result) => DispatchAction::Reply(Response::ok_serialize(id, &result)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "command/list" => {
                let config = state.config.clone();
                let registry = &state.discovery_for(None, None).registry;
                let result = CommandListResult {
                    commands: PluginState::build_commands(&config, registry),
                };
                DispatchAction::Reply(Response::ok_serialize(id, &result))
            }

            "command/invoke" => match handle_command_invoke(params, &mut state) {
                Ok(result) => DispatchAction::Reply(Response::ok_serialize(id, &result)),
                Err(err) => DispatchAction::Reply(Response::err(id, err)),
            },

            "shutdown" => DispatchAction::Shutdown(Response::ok(id, json!({}))),

            other => DispatchAction::Reply(Response::err(id, RpcError::method_not_found(other))),
        }
    })
    .await
    .context("failed to serve ox-plugin-skills NDJSON-RPC loop")
}

fn load_skill_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: LOAD_SKILL_TOOL_NAME.to_owned(),
        description: "Load the full instructions for an available skill by name.".to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Name of the skill to load."
                }
            },
            "required": ["name"]
        }),
        deferred: false,
        read_only: true,
        parallel_safe: true,
        backgroundable: false,
        subagent_only: false,
        display_arg: Some("name".to_owned()),
    }
}

fn handle_initialize(
    params: Value,
    state: &mut PluginState,
) -> std::result::Result<PluginManifest, RpcError> {
    let parsed: InitializeParams<SkillsConfig> = parse_optional_params("initialize", params)?;
    state.config = parsed.config;
    state.cache.clear();
    Ok(state.build_manifest())
}

fn handle_prompt_sections(
    params: Value,
    state: &mut PluginState,
) -> std::result::Result<PromptSectionsResult, RpcError> {
    let parsed: PromptSectionsParams = parse_optional_params("prompt/sections", params)?;
    let registry = &state
        .discovery_for(parsed.cwd.as_deref(), parsed.trusted)
        .registry;

    let mut parts = Vec::new();
    let mut preloaded_names = BTreeSet::new();
    let mut context_tags = Vec::new();

    for skill in registry.always_active() {
        match registry.load_body(&skill.name) {
            Ok(body) => {
                parts.push(format_skill_block(&skill.name, body.trim()));
                preloaded_names.insert(skill.name.clone());
                context_tags.push(skill_tag(&skill.name));
            }
            Err(err) => {
                tracing::warn!(
                    skill = %skill.name,
                    error = %err,
                    "failed to load always-active skill body"
                );
            }
        }
    }

    for raw_name in &parsed.pinned_context {
        let trimmed = raw_name.trim();
        let name = trimmed.strip_prefix(SKILL_TAG_PREFIX).unwrap_or(trimmed);
        if name.is_empty() || preloaded_names.contains(name) {
            continue;
        }
        match registry.load_body(name) {
            Ok(body) => {
                parts.push(format_skill_block(name, body.trim_end()));
                preloaded_names.insert(name.to_owned());
                context_tags.push(skill_tag(name));
            }
            Err(err) => {
                tracing::warn!(
                    skill = name,
                    error = %err,
                    "skipping missing or unreadable pinned skill"
                );
            }
        }
    }

    if let Some(index) = registry.prompt_index() {
        parts.push(index);
    }

    let sections = if parts.is_empty() {
        Vec::new()
    } else {
        vec![PromptSection::new("skills", parts.join("\n\n"))]
    };

    Ok(PromptSectionsResult {
        sections,
        context_tags,
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LoadSkillArgs {
    name: String,
}

fn handle_tool_call(
    params: Value,
    state: &mut PluginState,
) -> std::result::Result<ToolCallResult, RpcError> {
    let call: ToolCallParams = parse_params("tool/call", params)?;
    if call.name != LOAD_SKILL_TOOL_NAME {
        return Err(RpcError::method_not_found(&call.name));
    }

    let args: LoadSkillArgs = serde_json::from_value(call.arguments)
        .map_err(|err| RpcError::invalid_params(format!("invalid arguments: {err}")))?;
    let name = args.name.trim();
    if name.is_empty() {
        return Err(RpcError::invalid_params("name must not be empty"));
    }

    let registry = &state
        .discovery_for(call.cwd.as_deref(), call.trusted)
        .registry;
    match registry.load_body(name) {
        Ok(body) => {
            let line_count = body.lines().count();
            let line_word = if line_count == 1 { "line" } else { "lines" };
            let (snippet, truncated, omitted_lines) =
                truncate_display_text(&body, MAX_DISPLAY_LINES, MAX_DISPLAY_BYTES);
            let mut display = ToolDisplay::default()
                .with_summary(name)
                .with_preview(format!("{line_count} {line_word}"));
            if !snippet.is_empty() {
                display = display.with_block(DisplayBlock::Markdown {
                    title: None,
                    content: snippet,
                    truncated,
                    omitted_lines: truncated.then_some(omitted_lines).flatten(),
                });
            }
            let display = serde_json::to_value(display).ok();
            Ok(ToolCallResult {
                content: format_skill_block(name, &body),
                is_error: false,
                display,
                file_changes: Vec::new(),
                context_tags: vec![skill_tag(name)],
            })
        }

        Err(SkillError::NotFound(missing)) => Ok(ToolCallResult {
            content: format!("unknown skill: {missing}"),
            is_error: true,
            display: None,
            file_changes: Vec::new(),
            context_tags: Vec::new(),
        }),

        Err(err) => Ok(ToolCallResult {
            content: err.to_string(),
            is_error: true,
            display: None,
            file_changes: Vec::new(),
            context_tags: Vec::new(),
        }),
    }
}

fn handle_hook_invoke(
    params: Value,
    state: &mut PluginState,
) -> std::result::Result<PluginHookResult, RpcError> {
    let input: HookInput = parse_params("hook/invoke", params)?;
    let inline_trigger = state.config.inline_trigger_char();
    let registry = &state
        .discovery_for(Some(&input.cwd), input.trusted)
        .registry;

    match input.event {
        HookEvent::UserPromptSubmit => {
            let Some(trigger) = inline_trigger else {
                return Ok(PluginHookResult::default());
            };
            let Some(prompt) = input.prompt.as_deref() else {
                return Ok(PluginHookResult::default());
            };
            let (blocks, context_tags) =
                collect_inline_skill_blocks(prompt, trigger, registry, &input.active_context_tags);
            if blocks.is_empty() {
                return Ok(PluginHookResult::default());
            }
            Ok(PluginHookResult {
                system_message: Some(blocks.join("\n\n")),
                hook_specific_output: Some(HookSpecificOutput {
                    context_tags,
                    ..HookSpecificOutput::default()
                }),
                ..PluginHookResult::default()
            })
        }

        HookEvent::PostToolUse => {
            if input.tool_is_error == Some(true) {
                return Ok(PluginHookResult::default());
            }
            let Some(tool_name) = input.tool_name.as_deref() else {
                return Ok(PluginHookResult::default());
            };
            let file_path = input
                .tool_input
                .as_ref()
                .and_then(|args| extract_file_path(args, &input.cwd));

            let mut blocks = Vec::new();
            let mut context_tags = Vec::new();
            for skill in registry.matching_skills(tool_name, file_path) {
                if input
                    .active_context_tags
                    .iter()
                    .any(|tag| tag_matches_skill(tag, &skill.name))
                {
                    continue;
                }
                if let Ok(body) = registry.load_body(&skill.name) {
                    blocks.push(format_skill_block(&skill.name, body.trim_end()));
                    context_tags.push(skill_tag(&skill.name));
                }
            }
            if blocks.is_empty() {
                return Ok(PluginHookResult::default());
            }
            Ok(PluginHookResult {
                system_message: Some(blocks.join("\n\n")),
                hook_specific_output: Some(HookSpecificOutput {
                    context_tags,
                    ..HookSpecificOutput::default()
                }),
                ..PluginHookResult::default()
            })
        }

        HookEvent::PreCompact => {
            let (preserved_context, preserved_context_tags) = format_preserved_skills_block(
                &input.active_context_tags,
                &input.pinned_context,
                registry,
            );
            if preserved_context.is_none() {
                return Ok(PluginHookResult::default());
            }
            Ok(PluginHookResult {
                hook_specific_output: Some(HookSpecificOutput {
                    preserved_context,
                    preserved_context_tags,
                    ..HookSpecificOutput::default()
                }),
                ..PluginHookResult::default()
            })
        }

        _ => Ok(PluginHookResult::default()),
    }
}

fn handle_command_invoke(
    params: Value,
    state: &mut PluginState,
) -> std::result::Result<PluginCommandOutput, RpcError> {
    let invoke: CommandInvokeParams = parse_params("command/invoke", params)?;
    let registry = &state
        .discovery_for(invoke.context.cwd.as_deref(), invoke.trusted)
        .registry;

    if PluginState::list_command_name(registry) == Some(invoke.name.as_str()) {
        return Ok(PluginCommandOutput {
            content: render_skills_listing(registry),
            description: Some("Skills".to_owned()),
            mode: PluginCommandOutputMode::Markdown,
            view: None,
            manifest: None,
            context_tags: Vec::new(),
        });
    }

    let Some(skill) = registry.get(&invoke.name) else {
        return Err(RpcError::invalid_params(format!(
            "unknown skill `{}`",
            invoke.name
        )));
    };
    if !skill.user_invocable {
        return Err(RpcError::invalid_params(format!(
            "skill `{}` is not user-invocable",
            invoke.name
        )));
    }
    let body = registry
        .load_body(&skill.name)
        .map_err(|err| RpcError::internal_error(err.to_string()))?;
    let content = format_skill_prompt(&skill.name, &body, invoke.args.trim());
    Ok(PluginCommandOutput {
        content,
        description: Some(skill.description.clone()),
        mode: PluginCommandOutputMode::Prompt,
        view: None,
        manifest: None,
        context_tags: vec![skill_tag(&skill.name)],
    })
}

fn extract_file_path<'a>(arguments: &'a Value, cwd: &Path) -> Option<&'a str> {
    let raw = arguments
        .get("path")
        .or_else(|| arguments.get("file_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    (!is_directory_path(raw, cwd)).then_some(raw)
}

fn is_directory_path(raw: &str, cwd: &Path) -> bool {
    let path = Path::new(raw);
    raw.ends_with(['/', '\\'])
        || raw.ends_with("/.")
        || raw.ends_with("\\.")
        || path.file_name().is_none()
        || cwd.join(path).is_dir()
}

fn render_skills_listing(registry: &SkillRegistry) -> String {
    if registry.is_empty() {
        return "No skills discovered.".to_owned();
    }
    let mut out = String::from(indoc! {"
        # Skills

        | Skill | Activation | Description |
        | --- | --- | --- |
    "});
    for skill in registry.list() {
        let activation = match skill.activation {
            SkillActivation::Always => "always",
            SkillActivation::OnDemand => "on-demand",
        };
        let name = &skill.name;
        let description = &skill.description;
        _ = writeln!(out, "| `{name}` | {activation} | {description} |");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use indoc::indoc;
    use ox_protocol::plugin::{HookInput, PluginCommandOutputMode};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    use super::serve;

    async fn rpc_roundtrip(requests: Vec<Value>) -> Vec<Value> {
        let (client_read, server_write) = tokio::io::duplex(64 * 1024);
        let (server_read, mut client_write) = tokio::io::duplex(64 * 1024);

        let client_fut = async move {
            for req in &requests {
                let line = serde_json::to_string(req).expect("serialize request");
                client_write
                    .write_all(line.as_bytes())
                    .await
                    .expect("write request");
                client_write.write_all(b"\n").await.expect("write newline");
            }
            client_write.flush().await.expect("flush");
            drop(client_write);

            let mut reader = BufReader::new(client_read).lines();
            let mut responses = Vec::new();
            while let Some(line) = reader.next_line().await.expect("read response") {
                responses.push(serde_json::from_str(&line).expect("parse response"));
            }
            responses
        };

        let (server_res, responses) = tokio::join!(serve(server_read, server_write), client_fut);
        server_res.expect("server exited cleanly");
        responses
    }

    fn write_skill(root: &Path, name: &str, frontmatter: &str, body: &str) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("mkdir skill");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\n{frontmatter}\n---\n{body}\n"),
        )
        .expect("write SKILL.md");
    }

    fn write_sample_project_skills(root: &Path) {
        let project_skills = root.join(".ox").join("skills");
        write_skill(
            &project_skills,
            "always-policy",
            indoc! {"
                name: always-policy
                description: Always active
                activation: always"
            },
            "Always follow policy.",
        );
        write_skill(
            &project_skills,
            "rust",
            indoc! {"
                name: rust
                description: Rust guide
                on-files: ['*.rs']
                on-tools: [edit, read]
                on-match: any"
            },
            "Run clippy.",
        );
        write_skill(
            &project_skills,
            "review",
            indoc! {"
                name: review
                description: Review code
                user-invocable: true"
            },
            "Check edge cases.",
        );
    }

    fn init_request(cwd: &Path, trusted: bool) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocol_version": 1,
                "config": {
                    "cwd": cwd,
                    "trusted": trusted,
                    "include_global_roots": false
                }
            }
        })
    }

    #[tokio::test]
    async fn initialize_gates_project_skills_and_post_tool_hook_on_trust() {
        let dir = TempDir::new().expect("tempdir");
        write_sample_project_skills(dir.path());

        let untrusted = rpc_roundtrip(vec![
            init_request(dir.path(), false),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": {} }),
        ])
        .await;
        assert_eq!(
            untrusted[0]["result"]["services"][0]["summary"],
            "0 skill(s) discovered"
        );
        assert!(
            !untrusted[0]["result"]["hooks"]
                .as_array()
                .expect("hooks")
                .iter()
                .any(|h| h["event"] == "PostToolUse"),
            "PostToolUse must be omitted when no matcher skill is discovered"
        );

        let trusted = rpc_roundtrip(vec![
            init_request(dir.path(), true),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": {} }),
        ])
        .await;
        let manifest = &trusted[0]["result"];
        assert_eq!(manifest["name"], "skills");
        assert_eq!(manifest["services"][0]["summary"], "3 skill(s) discovered");
        assert!(
            manifest["hooks"]
                .as_array()
                .expect("hooks")
                .iter()
                .any(|h| h["event"] == "PostToolUse")
        );
    }

    #[tokio::test]
    async fn prompt_sections_tool_call_and_commands_emit_context_tags() {
        let dir = TempDir::new().expect("tempdir");
        write_sample_project_skills(dir.path());

        let responses = rpc_roundtrip(vec![
            init_request(dir.path(), true),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "prompt/sections",
                "params": {
                    "cwd": dir.path(),
                    "trusted": true,
                    "pinned_context": ["review"]
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tool/call",
                "params": {
                    "name": "load_skill",
                    "arguments": { "name": "rust" },
                    "cwd": dir.path(),
                    "trusted": true
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "command/invoke",
                "params": {
                    "name": "review",
                    "args": "src/lib.rs",
                    "context": { "cwd": dir.path() },
                    "trusted": true
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "command/invoke",
                "params": {
                    "name": "skills",
                    "args": "",
                    "context": { "cwd": dir.path() },
                    "trusted": true
                }
            }),
            json!({ "jsonrpc": "2.0", "id": 6, "method": "shutdown", "params": {} }),
        ])
        .await;

        let prompt_res = &responses[1]["result"];
        let prompt_body = prompt_res["sections"][0]["content"]
            .as_str()
            .expect("skills prompt body");
        assert!(prompt_body.contains("Always follow policy."));
        assert!(prompt_body.contains("Check edge cases."));
        assert!(prompt_body.contains("- rust: Rust guide"));
        assert_eq!(
            prompt_res["context_tags"],
            json!(["skill:always-policy", "skill:review"])
        );

        let tool_res = &responses[2]["result"];
        assert!(
            tool_res["content"]
                .as_str()
                .unwrap()
                .contains("Run clippy.")
        );
        assert_eq!(tool_res["context_tags"], json!(["skill:rust"]));

        let cmd_out: ox_protocol::plugin::PluginCommandOutput =
            serde_json::from_value(responses[3]["result"].clone()).expect("parse cmd output");
        assert_eq!(cmd_out.mode, PluginCommandOutputMode::Prompt);
        assert!(cmd_out.content.contains("Check edge cases."));
        assert!(cmd_out.content.contains("src/lib.rs"));
        assert_eq!(cmd_out.context_tags, vec!["skill:review"]);

        let list_out: ox_protocol::plugin::PluginCommandOutput =
            serde_json::from_value(responses[4]["result"].clone()).expect("parse list output");
        assert_eq!(list_out.mode, PluginCommandOutputMode::Markdown);
        assert!(list_out.content.contains("`rust`"));
    }

    #[tokio::test]
    async fn hooks_expand_inline_match_tools_and_preserve_compacted_skills() {
        let dir = TempDir::new().expect("tempdir");
        write_sample_project_skills(dir.path());

        let responses = rpc_roundtrip(vec![
            init_request(dir.path(), true),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "hook/invoke",
                "params": serde_json::to_value(
                    HookInput::user_prompt_submit(dir.path(), "please $review this")
                        .with_trusted(Some(true))
                ).expect("serialize hook")
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "hook/invoke",
                "params": serde_json::to_value(
                    HookInput::post_tool_use(
                        dir.path(),
                        "edit",
                        json!({ "path": "src/lib.rs" }),
                        "edited",
                        false,
                    )
                    .with_trusted(Some(true))
                ).expect("serialize post tool hook")
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "hook/invoke",
                "params": serde_json::to_value(
                    HookInput::pre_compact(dir.path(), None, Some("manual".into()), None)
                        .with_trusted(Some(true))
                        .with_active_context_tags(vec!["rust".into(), "skill:always-policy".into()])
                        .with_pinned_context(vec!["review".into()])
                ).expect("serialize pre_compact hook")
            }),
            json!({ "jsonrpc": "2.0", "id": 5, "method": "shutdown", "params": {} }),
        ])
        .await;

        let user_prompt_res = &responses[1]["result"];
        assert!(
            user_prompt_res["systemMessage"]
                .as_str()
                .unwrap()
                .contains("Check edge cases.")
        );
        assert_eq!(
            user_prompt_res["hookSpecificOutput"]["contextTags"],
            json!(["skill:review"])
        );

        let post_tool_res = &responses[2]["result"];
        assert!(
            post_tool_res["systemMessage"]
                .as_str()
                .unwrap()
                .contains("Run clippy.")
        );
        assert_eq!(
            post_tool_res["hookSpecificOutput"]["contextTags"],
            json!(["skill:rust"])
        );

        let pre_compact_res = &responses[3]["result"]["hookSpecificOutput"];
        let preserved = pre_compact_res["preservedContext"]
            .as_str()
            .expect("preserved context");
        assert!(preserved.contains("<active-skills>"));
        assert!(preserved.contains(r#"<skill name="rust">"#));
        assert!(!preserved.contains("always-policy"));
        assert_eq!(
            pre_compact_res["preservedContextTags"],
            json!(["skill:rust"])
        );
    }

    #[tokio::test]
    async fn server_handles_command_list_fallback_degraded_service_and_error_paths() {
        let dir = TempDir::new().expect("tempdir");
        let skills_root = dir.path().join(".ox").join("skills");
        write_skill(
            &skills_root,
            "skills",
            indoc! {"
                name: skills
                description: Collides with primary list command
                user-invocable: true"
            },
            "Skills body.",
        );
        write_skill(
            &skills_root,
            "list",
            indoc! {"
                name: list
                description: Collides with secondary list command
                user-invocable: true"
            },
            "List body.",
        );
        write_skill(
            &skills_root,
            "hidden",
            indoc! {"
                name: hidden
                description: Model only
                user-invocable: false
                on-files: ['**/*.rs']
                on-tools: [read]"
            },
            "Hidden body.",
        );
        write_skill(
            &skills_root,
            "broken",
            indoc! {"
                name: broken
                description: Malformed activation
                activation: nope"
            },
            "Broken.",
        );
        std::fs::create_dir_all(dir.path().join("src")).expect("create src dir");

        let responses = rpc_roundtrip(vec![
            init_request(dir.path(), true),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "command/list", "params": {} }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "prompt/sections",
                "params": {
                    "cwd": dir.path(),
                    "trusted": true,
                    "pinned_context": ["skill:hidden"]
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tool/call",
                "params": {
                    "name": "load_skill",
                    "arguments": { "name": "missing" },
                    "cwd": dir.path(),
                    "trusted": true
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "command/invoke",
                "params": {
                    "name": "hidden",
                    "args": "",
                    "context": { "cwd": dir.path() },
                    "trusted": true
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "hook/invoke",
                "params": serde_json::to_value(
                    HookInput::post_tool_use(
                        dir.path(),
                        "read",
                        json!({ "path": "src" }),
                        "dir listing",
                        false,
                    )
                    .with_trusted(Some(true))
                ).expect("serialize dir hook")
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "hook/invoke",
                "params": serde_json::to_value(
                    HookInput::post_tool_use(
                        dir.path(),
                        "read",
                        json!({ "path": "src/lib.rs" }),
                        "error",
                        true,
                    )
                    .with_trusted(Some(true))
                ).expect("serialize error hook")
            }),
            json!({ "jsonrpc": "2.0", "id": 8, "method": "shutdown", "params": {} }),
        ])
        .await;

        let service = &responses[0]["result"]["services"][0];
        assert_eq!(service["state"], "degraded");
        assert!(
            service["summary"]
                .as_str()
                .unwrap()
                .contains("3 skill(s) discovered with 1 error(s)")
        );

        let cmd_names: Vec<&str> = responses[1]["result"]["commands"]
            .as_array()
            .expect("commands")
            .iter()
            .filter_map(|cmd| cmd["name"].as_str())
            .collect();
        assert!(cmd_names.contains(&"list-skills"), "{cmd_names:?}");

        assert_eq!(
            responses[2]["result"]["context_tags"],
            json!(["skill:hidden"])
        );
        assert_eq!(responses[3]["result"]["is_error"], json!(true));
        assert_eq!(
            responses[4]["error"]["code"],
            json!(ox_jsonrpc::INVALID_PARAMS)
        );
        assert!(
            responses[4]["error"]["message"]
                .as_str()
                .expect("error message")
                .contains("not user-invocable"),
            "unexpected error: {}",
            responses[4]["error"]
        );
        assert!(responses[5]["result"].get("systemMessage").is_none());
        assert!(responses[6]["result"].get("systemMessage").is_none());
    }
}
