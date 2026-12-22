use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;

use indoc::indoc;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::display::{DisplayBlock, DisplayField, ToolDisplay};
use crate::plugin::{
    AttachmentConvertParams, AttachmentConvertResult, CommandInvokeParams, CommandListResult,
    CompactionRpcParams, CompactionRpcResult, HookErrorPolicy, HookEvent, HookInput,
    HookSpecificOutput, HookUsage, HostAskPermissionParams, HostAskPermissionResult,
    HostCapabilities, HostCompleteParams, HostCompleteResult, HostInvokeToolParams,
    HostInvokeToolResult, HostListPeersParams, HostListPeersResult, HostLogLevel, HostLogParams,
    HostSendMessageParams, HostSendMessageResult, InitializeParams, InputModality,
    NegotiatedProtocol, PROTOCOL_VERSION, PeerSessionInfo, PermissionDecision, PluginCapabilities,
    PluginCommand, PluginCommandArg, PluginCommandContext, PluginCommandOutput,
    PluginCommandOutputMode, PluginConfig, PluginHint, PluginHookResult, PluginHookSubscription,
    PluginManifest, PluginServiceState, PluginServiceStatus, PromptSection, PromptSectionsParams,
    PromptSectionsResult, PromptWaitKind, ProtocolVersionMismatch, ReasoningEffort,
    SUPPORTED_PROTOCOL_VERSIONS, ServiceRestartParams, ServiceRestartResult,
    SessionContextSnapshot, SessionMode, TaskCancelParams, TaskCancelResult, TaskFinalState,
    TaskFinishedParams, TaskOutputParams, TaskOutputStream, TaskStartedParams, ToolCallParams,
    ToolCallResult, ToolDefinition, negotiate_protocol,
};
use crate::tui::{
    AnsiPalette, ContextInput, GlyphsInput, ModelInput, PluginThemeInput, PluginViewPayload,
    RenderContextInput, StatusLineInput, StatusLineOutput, ThemeInput, ThemeStyle, ViewFilter,
    ViewTab,
};

#[test]
fn wire_schema_matches_golden() {
    let golden_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("schemas/v1/wire-schema.json");
    let current = current_v1_wire_schema();
    let force_update = std::env::var_os("FORCE_UPDATE_WIRE_SCHEMA").is_some();
    let update = std::env::var_os("UPDATE_WIRE_SCHEMA").is_some();

    if !golden_path.exists() {
        assert!(
            update || force_update,
            "missing golden wire schema at {}. Re-run with UPDATE_WIRE_SCHEMA=1 to generate it.",
            golden_path.display()
        );
        if let Some(parent) = golden_path.parent() {
            std::fs::create_dir_all(parent).expect("create schemas/v1 directory");
        }
        let formatted = format!(
            "{}\n",
            serde_json::to_string_pretty(&current).expect("format schema")
        );
        std::fs::write(&golden_path, formatted).expect("write golden schema");
        return;
    }

    let raw_golden = std::fs::read_to_string(&golden_path).expect("read golden wire schema");
    let golden: Value = serde_json::from_str(&raw_golden).expect("parse golden wire schema");

    let breaking = check_schema_compatibility(&golden, &current);
    if !breaking.is_empty() && !force_update {
        let details = breaking
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n  - ");
        panic!(
            "breaking v1 wire schema change detected (must be additive within v1, bump protocol version or set FORCE_UPDATE_WIRE_SCHEMA=1 if intentional):\n  - {details}"
        );
    }

    if current != golden {
        if update || force_update {
            let formatted = format!(
                "{}\n",
                serde_json::to_string_pretty(&current).expect("format updated schema")
            );
            std::fs::write(&golden_path, formatted).expect("update golden schema");
            return;
        }
        panic!(
            "v1 wire schema drifted from {} (change is additive-compatible, so re-run with UPDATE_WIRE_SCHEMA=1 to refresh the golden file)",
            golden_path.display()
        );
    }
}

#[test]
fn negotiate_protocol_handles_explicit_supported_and_mismatches() {
    let base_manifest = |protocol_version: Option<u32>, supported: Vec<u32>| PluginManifest {
        protocol_version,
        supported_protocol_versions: supported,
        capabilities: PluginCapabilities {
            cancellation: true,
            dynamic_prompt_sections: true,
            ..PluginCapabilities::default()
        },
        ..PluginManifest::new("demo", "0.1.0")
    };

    let explicit_ok = base_manifest(Some(1), vec![1, 2]);
    assert_eq!(
        negotiate_protocol(SUPPORTED_PROTOCOL_VERSIONS, &explicit_ok),
        Ok(NegotiatedProtocol {
            version: 1,
            capabilities: explicit_ok.capabilities.clone(),
        })
    );

    let explicit_err = base_manifest(Some(2), vec![1, 2]);
    assert_eq!(
        negotiate_protocol(&[1], &explicit_err),
        Err(ProtocolVersionMismatch {
            host_versions: vec![1],
            plugin_versions: vec![2],
        })
    );
    assert!(
        negotiate_protocol(&[1], &explicit_err)
            .unwrap_err()
            .to_string()
            .contains("incompatible plugin protocol version")
    );

    let multi_ok = base_manifest(None, vec![1, 2, 3]);
    assert_eq!(
        negotiate_protocol(&[1, 2], &multi_ok),
        Ok(NegotiatedProtocol {
            version: 2,
            capabilities: multi_ok.capabilities.clone(),
        })
    );

    let multi_err = base_manifest(None, vec![2, 3]);
    assert_eq!(
        negotiate_protocol(&[1], &multi_err),
        Err(ProtocolVersionMismatch {
            host_versions: vec![1],
            plugin_versions: vec![2, 3],
        })
    );

    let versionless = base_manifest(None, Vec::new());
    let versionless_err = negotiate_protocol(&[PROTOCOL_VERSION], &versionless)
        .expect_err("versionless manifest must be rejected");
    assert_eq!(
        versionless_err,
        ProtocolVersionMismatch {
            host_versions: vec![PROTOCOL_VERSION],
            plugin_versions: Vec::new(),
        }
    );
    assert!(
        versionless_err
            .to_string()
            .contains("advertised no protocol versions"),
        "unexpected mismatch display: {versionless_err}"
    );
}

#[test]
fn v1_wire_types_tolerate_unknown_fields() {
    fn assert_open(path: &str, node: &Value) {
        match node {
            Value::Object(map) => {
                assert_ne!(
                    map.get("additionalProperties"),
                    Some(&Value::Bool(false)),
                    "wire schema node `{path}` forbids unknown fields (`additionalProperties: false`)"
                );
                for (key, value) in map {
                    assert_open(&format!("{path}.{key}"), value);
                }
            }
            Value::Array(items) => {
                for (idx, item) in items.iter().enumerate() {
                    assert_open(&format!("{path}[{idx}]"), item);
                }
            }
            _ => {}
        }
    }

    assert_open("$", &current_v1_wire_schema());

    assert_tolerates_unknown::<PluginManifest>(
        "PluginManifest",
        json!({ "name": "demo", "version": "0.1.0" }),
    );
    assert_tolerates_unknown::<StatusLineInput>(
        "StatusLineInput",
        json!({ "model": { "id": "test-model" }, "context": { "used_tokens": 0 } }),
    );
}

#[test]
fn check_schema_compatibility_allows_additive_and_rejects_breaking_changes() {
    let golden = json!({
        "Demo": {
            "type": "object",
            "properties": {
                "name": { "type": "string" },
                "mode": { "type": "string", "enum": ["a", "b"] },
                "tag": { "const": "v1" },
                "block": {
                    "oneOf": [
                        {
                            "type": "object",
                            "properties": {
                                "type": { "const": "text" },
                                "content": { "type": "string" }
                            },
                            "required": ["type", "content"]
                        }
                    ]
                }
            },
            "required": ["name"]
        }
    });

    let additive = json!({
        "Demo": {
            "type": "object",
            "properties": {
                "name": { "type": ["string", "null"] },
                "mode": { "type": "string", "enum": ["a", "b", "c"] },
                "tag": { "const": "v1" },
                "extra": { "type": ["integer", "null"] },
                "block": {
                    "oneOf": [
                        {
                            "type": "object",
                            "properties": {
                                "type": { "const": "text" },
                                "content": { "type": "string" }
                            },
                            "required": ["type", "content"]
                        },
                        {
                            "type": "object",
                            "properties": {
                                "type": { "const": "code" },
                                "content": { "type": "string" }
                            },
                            "required": ["type", "content"]
                        }
                    ]
                }
            },
            "required": ["name"]
        },
        "NewDto": {
            "type": "object",
            "properties": {}
        }
    });
    assert_eq!(check_schema_compatibility(&golden, &additive), Vec::new());

    let removed_dto = json!({});
    let mut removed_prop = golden.clone();
    _ = removed_prop["Demo"]["properties"]
        .as_object_mut()
        .expect("properties should be a JSON object")
        .remove("mode");
    let mut newly_required = golden.clone();
    newly_required["Demo"]["required"] = json!(["name", "mode"]);
    let mut bad_type = golden.clone();
    bad_type["Demo"]["properties"]["name"] = json!({ "type": "integer" });
    let mut narrowed_scalar_to_union = golden.clone();
    narrowed_scalar_to_union["Demo"]["properties"]["name"] =
        json!({ "oneOf": [{ "const": "only_this" }, { "type": "integer" }] });
    let mut removed_enum = golden.clone();
    removed_enum["Demo"]["properties"]["mode"] = json!({ "type": "string", "enum": ["a"] });
    let mut removed_const = golden.clone();
    removed_const["Demo"]["properties"]["tag"] = json!({ "const": "v2" });
    let mut removed_union = golden.clone();
    removed_union["Demo"]["properties"]["block"] = json!({ "oneOf": [] });
    let mut closed_object = golden.clone();
    closed_object["Demo"]["additionalProperties"] = json!(false);

    for (label, candidate) in [
        ("removed_dto", removed_dto),
        ("removed_prop", removed_prop),
        ("newly_required", newly_required),
        ("bad_type", bad_type),
        ("narrowed_scalar_to_union", narrowed_scalar_to_union),
        ("removed_enum", removed_enum),
        ("removed_const", removed_const),
        ("removed_union", removed_union),
        ("closed_object", closed_object),
    ] {
        assert_ne!(
            check_schema_compatibility(&golden, &candidate),
            Vec::new(),
            "breaking case `{label}` must fail compatibility check"
        );
    }
}

#[test]
fn check_schema_compatibility_rejects_unconstrained_narrowing_and_allows_widening() {
    let wrap = |prop: Value| {
        json!({
            "Demo": {
                "type": "object",
                "properties": { "arguments": prop }
            }
        })
    };

    for (label, golden, current) in [
        (
            "empty_object_to_string",
            json!({}),
            json!({ "type": "string" }),
        ),
        (
            "bool_true_to_string",
            json!(true),
            json!({ "type": "string" }),
        ),
        (
            "described_unconstrained_to_string",
            json!({ "description": "arbitrary JSON" }),
            json!({ "type": "string" }),
        ),
        (
            "unconstrained_to_not_empty",
            json!({}),
            json!({ "not": {} }),
        ),
        (
            "any_of_with_true_to_string",
            json!({ "anyOf": [{ "type": "string" }, true] }),
            json!({ "type": "string" }),
        ),
        (
            "unconstrained_array_items_to_string",
            json!({ "type": "array", "items": true }),
            json!({ "type": "array", "items": { "type": "string" } }),
        ),
        (
            "additional_properties_true_to_string",
            json!({ "type": "object", "additionalProperties": true }),
            json!({ "type": "object", "additionalProperties": { "type": "string" } }),
        ),
    ] {
        assert_ne!(
            check_schema_compatibility(&wrap(golden), &wrap(current)),
            Vec::new(),
            "unconstrained narrowing case `{label}` must fail compatibility check"
        );
    }

    for (label, golden, current) in [
        (
            "string_to_empty_object",
            json!({ "type": "string" }),
            json!({}),
        ),
        (
            "string_to_bool_true",
            json!({ "type": "string" }),
            json!(true),
        ),
        ("bool_true_to_empty_object", json!(true), json!({})),
        (
            "string_to_any_of_with_true",
            json!({ "type": "string" }),
            json!({ "anyOf": [{ "type": "string" }, true] }),
        ),
        (
            "additional_properties_string_to_true",
            json!({ "type": "object", "additionalProperties": { "type": "string" } }),
            json!({ "type": "object", "additionalProperties": true }),
        ),
    ] {
        assert_eq!(
            check_schema_compatibility(&wrap(golden), &wrap(current)),
            Vec::new(),
            "widening or equivalent unconstrained case `{label}` must pass compatibility check"
        );
    }
}

#[test]
fn normalize_description_folds_single_wraps_and_preserves_structure() {
    let wrapped_paragraphs = indoc! {"
        First paragraph wraps
        across two lines.

        Second paragraph also wraps
        across lines without double spaces."
    };
    assert_eq!(
        normalize_description(wrapped_paragraphs),
        "First paragraph wraps across two lines.\n\nSecond paragraph also wraps across lines without double spaces."
    );

    let list_and_blocks = indoc! {r#"
        Supported modes:
        - auto
        - plan

        Steps:
        1. Read config
        2. Run hook

        Example:

        ```json
        {
          "a": 1,

          "b": 2
        }
        ```

            indented line one
            indented line two"#
    };
    assert_eq!(normalize_description(list_and_blocks), list_and_blocks);

    let mut schema = json!({
        "description": "Outer\ndescription.",
        "properties": {
            "description": {
                "description": "Field\ndescription.",
                "default": { "description": "Keep\nliteral." },
                "type": "string"
            },
            "default": {
                "description": "Default\nvalue.",
                "type": "string"
            }
        }
    });
    normalize_schema_descriptions(&mut schema);
    assert_eq!(schema["description"], json!("Outer description."));
    assert_eq!(
        schema["properties"]["description"]["description"],
        json!("Field description.")
    );
    assert_eq!(
        schema["properties"]["description"]["default"]["description"],
        json!("Keep\nliteral.")
    );
    assert_eq!(
        schema["properties"]["default"]["description"],
        json!("Default value.")
    );
}

fn current_v1_wire_schema() -> Value {
    let mut schemas = BTreeMap::new();

    insert_schema::<AttachmentConvertParams>(&mut schemas, "AttachmentConvertParams");
    insert_schema::<AttachmentConvertResult>(&mut schemas, "AttachmentConvertResult");
    insert_schema::<CommandInvokeParams>(&mut schemas, "CommandInvokeParams");
    insert_schema::<CommandListResult>(&mut schemas, "CommandListResult");
    insert_schema::<CompactionRpcParams>(&mut schemas, "CompactionRpcParams");
    insert_schema::<CompactionRpcResult>(&mut schemas, "CompactionRpcResult");
    insert_schema::<HookErrorPolicy>(&mut schemas, "HookErrorPolicy");
    insert_schema::<HookEvent>(&mut schemas, "HookEvent");
    insert_schema::<HookInput>(&mut schemas, "HookInput");
    insert_schema::<HookSpecificOutput>(&mut schemas, "HookSpecificOutput");
    insert_schema::<HookUsage>(&mut schemas, "HookUsage");
    insert_schema::<HostAskPermissionParams>(&mut schemas, "HostAskPermissionParams");
    insert_schema::<HostAskPermissionResult>(&mut schemas, "HostAskPermissionResult");
    insert_schema::<HostCapabilities>(&mut schemas, "HostCapabilities");
    insert_schema::<HostCompleteParams>(&mut schemas, "HostCompleteParams");
    insert_schema::<HostCompleteResult>(&mut schemas, "HostCompleteResult");
    insert_schema::<HostInvokeToolParams>(&mut schemas, "HostInvokeToolParams");
    insert_schema::<HostInvokeToolResult>(&mut schemas, "HostInvokeToolResult");
    insert_schema::<HostListPeersParams>(&mut schemas, "HostListPeersParams");
    insert_schema::<HostListPeersResult>(&mut schemas, "HostListPeersResult");
    insert_schema::<HostLogLevel>(&mut schemas, "HostLogLevel");
    insert_schema::<HostLogParams>(&mut schemas, "HostLogParams");
    insert_schema::<HostSendMessageParams>(&mut schemas, "HostSendMessageParams");
    insert_schema::<HostSendMessageResult>(&mut schemas, "HostSendMessageResult");
    insert_schema::<InitializeParams>(&mut schemas, "InitializeParams");
    insert_schema::<InputModality>(&mut schemas, "InputModality");
    insert_schema::<PeerSessionInfo>(&mut schemas, "PeerSessionInfo");
    insert_schema::<PermissionDecision>(&mut schemas, "PermissionDecision");
    insert_schema::<PluginCapabilities>(&mut schemas, "PluginCapabilities");
    insert_schema::<PluginCommand>(&mut schemas, "PluginCommand");
    insert_schema::<PluginCommandArg>(&mut schemas, "PluginCommandArg");
    insert_schema::<PluginCommandContext>(&mut schemas, "PluginCommandContext");
    insert_schema::<PluginCommandOutput>(&mut schemas, "PluginCommandOutput");
    insert_schema::<PluginCommandOutputMode>(&mut schemas, "PluginCommandOutputMode");
    insert_schema::<PluginConfig>(&mut schemas, "PluginConfig");
    insert_schema::<PluginHint>(&mut schemas, "PluginHint");
    insert_schema::<PluginHookResult>(&mut schemas, "PluginHookResult");
    insert_schema::<PluginHookSubscription>(&mut schemas, "PluginHookSubscription");
    insert_schema::<PluginManifest>(&mut schemas, "PluginManifest");
    insert_schema::<PluginServiceState>(&mut schemas, "PluginServiceState");
    insert_schema::<PluginServiceStatus>(&mut schemas, "PluginServiceStatus");
    insert_schema::<PromptSection>(&mut schemas, "PromptSection");
    insert_schema::<PromptSectionsParams>(&mut schemas, "PromptSectionsParams");
    insert_schema::<PromptSectionsResult>(&mut schemas, "PromptSectionsResult");
    insert_schema::<PromptWaitKind>(&mut schemas, "PromptWaitKind");
    insert_schema::<ReasoningEffort>(&mut schemas, "ReasoningEffort");
    insert_schema::<ServiceRestartParams>(&mut schemas, "ServiceRestartParams");
    insert_schema::<ServiceRestartResult>(&mut schemas, "ServiceRestartResult");
    insert_schema::<SessionContextSnapshot>(&mut schemas, "SessionContextSnapshot");
    insert_schema::<SessionMode>(&mut schemas, "SessionMode");
    insert_schema::<TaskCancelParams>(&mut schemas, "TaskCancelParams");
    insert_schema::<TaskCancelResult>(&mut schemas, "TaskCancelResult");
    insert_schema::<TaskFinalState>(&mut schemas, "TaskFinalState");
    insert_schema::<TaskFinishedParams>(&mut schemas, "TaskFinishedParams");
    insert_schema::<TaskOutputParams>(&mut schemas, "TaskOutputParams");
    insert_schema::<TaskOutputStream>(&mut schemas, "TaskOutputStream");
    insert_schema::<TaskStartedParams>(&mut schemas, "TaskStartedParams");
    insert_schema::<ToolCallParams>(&mut schemas, "ToolCallParams");
    insert_schema::<ToolCallResult>(&mut schemas, "ToolCallResult");
    insert_schema::<ToolDefinition>(&mut schemas, "ToolDefinition");

    insert_schema::<DisplayBlock>(&mut schemas, "DisplayBlock");
    insert_schema::<DisplayField>(&mut schemas, "DisplayField");
    insert_schema::<ToolDisplay>(&mut schemas, "ToolDisplay");

    insert_schema::<AnsiPalette>(&mut schemas, "AnsiPalette");
    insert_schema::<ContextInput>(&mut schemas, "ContextInput");
    insert_schema::<GlyphsInput>(&mut schemas, "GlyphsInput");
    insert_schema::<ModelInput>(&mut schemas, "ModelInput");
    insert_schema::<PluginThemeInput>(&mut schemas, "PluginThemeInput");
    insert_schema::<PluginViewPayload>(&mut schemas, "PluginViewPayload");
    insert_schema::<RenderContextInput>(&mut schemas, "RenderContextInput");
    insert_schema::<StatusLineInput>(&mut schemas, "StatusLineInput");
    insert_schema::<StatusLineOutput>(&mut schemas, "StatusLineOutput");
    insert_schema::<ThemeInput>(&mut schemas, "ThemeInput");
    insert_schema::<ThemeStyle>(&mut schemas, "ThemeStyle");
    insert_schema::<ViewFilter>(&mut schemas, "ViewFilter");
    insert_schema::<ViewTab>(&mut schemas, "ViewTab");

    serde_json::to_value(schemas).expect("serialize v1 schema map")
}

fn insert_schema<T: JsonSchema>(map: &mut BTreeMap<String, Value>, name: &str) {
    let schema = schemars::schema_for!(T);
    let mut value = serde_json::to_value(schema).expect("serialize JSON schema");
    normalize_schema_descriptions(&mut value);
    _ = map.insert(name.to_owned(), value);
}

fn normalize_schema_descriptions(node: &mut Value) {
    match node {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                if matches!(key.as_str(), "default" | "const" | "enum" | "examples") {
                    continue;
                }
                if matches!(
                    key.as_str(),
                    "properties"
                        | "patternProperties"
                        | "$defs"
                        | "definitions"
                        | "dependentSchemas"
                ) && let Value::Object(entries) = value
                {
                    for subschema in entries.values_mut() {
                        normalize_schema_descriptions(subschema);
                    }
                } else if key == "description"
                    && let Value::String(text) = value
                {
                    *text = normalize_description(text);
                } else {
                    normalize_schema_descriptions(value);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                normalize_schema_descriptions(item);
            }
        }
        _ => {}
    }
}

fn normalize_description(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_fence: Option<(char, usize)> = None;
    let mut prev_was_prose = false;
    let mut pending_blank = false;

    for raw_line in text.lines() {
        let line = raw_line.trim_end();

        if let Some((fence_char, fence_len)) = in_fence {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(line);
            if is_closing_fence(line, fence_char, fence_len) {
                in_fence = None;
            }
            prev_was_prose = false;
            continue;
        }

        if let Some(fence) = opening_fence(line) {
            push_line_break(&mut out, &mut pending_blank);
            out.push_str(line);
            in_fence = Some(fence);
            prev_was_prose = false;
            continue;
        }

        if line.trim().is_empty() {
            if !out.is_empty() {
                pending_blank = true;
            }
            prev_was_prose = false;
            continue;
        }

        if is_non_prose_line(line) {
            push_line_break(&mut out, &mut pending_blank);
            out.push_str(line);
            prev_was_prose = false;
            continue;
        }

        if prev_was_prose {
            out.push(' ');
        } else {
            push_line_break(&mut out, &mut pending_blank);
        }
        out.push_str(line.trim_start());
        prev_was_prose = true;
    }

    out
}

fn is_closing_fence(line: &str, fence_char: char, fence_len: usize) -> bool {
    let trimmed = strip_up_to_three_spaces(line);
    let count = trimmed.chars().take_while(|&c| c == fence_char).count();
    count >= fence_len && trimmed[count..].trim().is_empty()
}

fn opening_fence(line: &str) -> Option<(char, usize)> {
    let trimmed = strip_up_to_three_spaces(line);
    let fence_char = trimmed.chars().next()?;
    if fence_char != '`' && fence_char != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == fence_char).count();
    if count < 3 {
        return None;
    }
    if fence_char == '`' && trimmed[count..].contains('`') {
        return None;
    }
    Some((fence_char, count))
}

fn strip_up_to_three_spaces(line: &str) -> &str {
    let spaces = line.bytes().take(3).take_while(|&b| b == b' ').count();
    &line[spaces..]
}

fn push_line_break(out: &mut String, pending_blank: &mut bool) {
    if out.is_empty() {
        *pending_blank = false;
        return;
    }
    if *pending_blank {
        out.push_str("\n\n");
        *pending_blank = false;
    } else {
        out.push('\n');
    }
}

fn is_non_prose_line(line: &str) -> bool {
    if line.starts_with("    ") || line.starts_with('\t') {
        return true;
    }
    let trimmed = line.trim_start();
    trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
        || trimmed.starts_with("+ ")
        || trimmed.starts_with("> ")
        || trimmed == ">"
        || trimmed.starts_with('|')
        || is_heading(trimmed)
        || is_ordered_list_item(trimmed)
}

fn is_heading(trimmed: &str) -> bool {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes)
        && trimmed[hashes..]
            .chars()
            .next()
            .is_none_or(char::is_whitespace)
}

fn is_ordered_list_item(trimmed: &str) -> bool {
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    let rest = &trimmed[digits..];
    rest.starts_with(". ") || rest.starts_with(") ")
}

fn check_schema_compatibility(golden: &Value, current: &Value) -> Vec<SchemaBreakingChange> {
    let mut changes = Vec::new();
    let Some(golden_map) = golden.as_object() else {
        changes.push(SchemaBreakingChange {
            path: "$".into(),
            reason: "golden wire schema root must be a JSON object".into(),
        });
        return changes;
    };
    let Some(current_map) = current.as_object() else {
        changes.push(SchemaBreakingChange {
            path: "$".into(),
            reason: "current wire schema root must be a JSON object".into(),
        });
        return changes;
    };

    for (dto_name, golden_schema) in golden_map {
        let Some(current_schema) = current_map.get(dto_name) else {
            changes.push(SchemaBreakingChange {
                path: dto_name.clone(),
                reason: "removed DTO".into(),
            });
            continue;
        };

        let mut ctx =
            SchemaCompareCtx::new(extract_defs(golden_schema), extract_defs(current_schema));
        ctx.compare(dto_name, golden_schema, current_schema);
        changes.extend(ctx.changes);
    }

    changes
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SchemaBreakingChange {
    path: String,
    reason: String,
}

impl fmt::Display for SchemaBreakingChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.reason)
    }
}

struct SchemaCompareCtx<'a> {
    g_defs: Option<&'a serde_json::Map<String, Value>>,
    c_defs: Option<&'a serde_json::Map<String, Value>>,
    visited: BTreeSet<(String, String)>,
    changes: Vec<SchemaBreakingChange>,
}

impl<'a> SchemaCompareCtx<'a> {
    fn new(
        g_defs: Option<&'a serde_json::Map<String, Value>>,
        c_defs: Option<&'a serde_json::Map<String, Value>>,
    ) -> Self {
        Self {
            g_defs,
            c_defs,
            visited: BTreeSet::new(),
            changes: Vec::new(),
        }
    }

    fn push(&mut self, path: impl Into<String>, reason: impl Into<String>) {
        self.changes.push(SchemaBreakingChange {
            path: path.into(),
            reason: reason.into(),
        });
    }

    fn compare(&mut self, path: &str, golden_raw: &Value, current_raw: &Value) {
        let (golden, g_ref) = resolve_ref(golden_raw, self.g_defs);
        let (current, c_ref) = resolve_ref(current_raw, self.c_defs);

        if let (Some(gr), Some(cr)) = (g_ref, c_ref)
            && !self.visited.insert((gr.to_owned(), cr.to_owned()))
        {
            return;
        }
        if is_unconstrained_schema(current) {
            return;
        }
        if is_unconstrained_schema(golden) {
            self.push(path, "narrowed unconstrained schema to constrained schema");
            return;
        }

        match (
            unwrap_nullable_union(golden),
            unwrap_nullable_union(current),
        ) {
            (Some(g_inner), Some(c_inner)) => {
                self.compare(path, g_inner, c_inner);
                return;
            }
            (None, Some(c_inner)) => {
                self.compare(path, golden, c_inner);
                return;
            }
            (Some(g_inner), None) => {
                if !schema_types(current).is_some_and(|t| t.contains("null")) {
                    self.push(path, "narrowed nullable schema to non-nullable");
                }
                self.compare(path, g_inner, current);
                return;
            }
            (None, None) => {}
        }

        self.compare_scalar_constraints(path, golden, current);
        self.compare_object_and_collections(path, golden, current);
        self.compare_unions(path, golden, current);
    }

    fn compare_scalar_constraints(&mut self, path: &str, golden: &Value, current: &Value) {
        if golden.get("additionalProperties") != Some(&Value::Bool(false))
            && current.get("additionalProperties") == Some(&Value::Bool(false))
        {
            self.push(path, "introduced `additionalProperties: false`");
        }

        if let Some(g_const) = golden.get("const")
            && !current_allows_literal(current, g_const)
        {
            self.push(path, format!("removed const discriminator {g_const}"));
        }

        if let Some(g_enum) = golden.get("enum").and_then(Value::as_array) {
            for val in g_enum {
                if !current_allows_literal(current, val) {
                    self.push(path, format!("removed enum value {val}"));
                }
            }
        }

        if let Some(g_types) = schema_types(golden) {
            let golden_has_literal_restriction =
                golden.get("const").is_some() || golden.get("enum").is_some();
            if golden_has_literal_restriction {
                if let Some(c_types) = schema_types(current) {
                    for ty in &g_types {
                        if !c_types.contains(ty) {
                            self.push(
                                path,
                                format!(
                                    "incompatible or narrowed type: golden allowed `{ty}`, current allows {c_types:?}"
                                ),
                            );
                        }
                    }
                }
            } else {
                for ty in &g_types {
                    if !current_allows_unconstrained_type(current, ty) {
                        self.push(
                            path,
                            format!(
                                "incompatible or narrowed type: golden allowed unconstrained `{ty}`, current narrows or omits it"
                            ),
                        );
                    }
                }
            }
        }
    }

    fn compare_object_and_collections(&mut self, path: &str, golden: &Value, current: &Value) {
        if let Some(g_props) = golden.get("properties").and_then(Value::as_object) {
            let c_props = current.get("properties").and_then(Value::as_object);
            for (prop_name, g_prop) in g_props {
                let prop_path = format!("{path}.{prop_name}");
                let Some(c_prop) = c_props.and_then(|map| map.get(prop_name)) else {
                    self.push(prop_path, "removed property");
                    continue;
                };
                self.compare(&prop_path, g_prop, c_prop);
            }
        }

        let g_required: BTreeSet<&str> = golden
            .get("required")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if let Some(c_req_arr) = current.get("required").and_then(Value::as_array) {
            for req in c_req_arr.iter().filter_map(Value::as_str) {
                if !g_required.contains(req) {
                    self.push(format!("{path}.{req}"), "newly required property");
                }
            }
        }

        if let (Some(g_items), Some(c_items)) = (golden.get("items"), current.get("items")) {
            self.compare(&format!("{path}[]"), g_items, c_items);
        }
        if let Some(g_prefix) = golden.get("prefixItems").and_then(Value::as_array) {
            match current.get("prefixItems").and_then(Value::as_array) {
                Some(c_prefix) if c_prefix.len() == g_prefix.len() => {
                    for (idx, (g_item, c_item)) in g_prefix.iter().zip(c_prefix.iter()).enumerate()
                    {
                        self.compare(&format!("{path}[{idx}]"), g_item, c_item);
                    }
                }
                _ => self.push(path, "incompatible tuple `prefixItems` shape"),
            }
        }

        if let (Some(g_add), Some(c_add)) = (
            golden
                .get("additionalProperties")
                .filter(|v| v.is_object() || v.is_boolean()),
            current
                .get("additionalProperties")
                .filter(|v| v.is_object() || v.is_boolean()),
        ) {
            self.compare(&format!("{path}.*"), g_add, c_add);
        }
    }

    fn compare_unions(&mut self, path: &str, golden: &Value, current: &Value) {
        for keyword in ["oneOf", "anyOf"] {
            let Some(g_variants) = golden.get(keyword).and_then(Value::as_array) else {
                continue;
            };
            let Some(c_variants) = current
                .get(keyword)
                .or_else(|| current.get("oneOf"))
                .or_else(|| current.get("anyOf"))
                .and_then(Value::as_array)
            else {
                self.push(path, format!("removed `{keyword}` union"));
                continue;
            };

            for (idx, g_var) in g_variants.iter().enumerate() {
                if let Some(disc) = union_variant_discriminator(g_var) {
                    let matched = c_variants
                        .iter()
                        .find(|c_var| union_variant_discriminator(c_var).as_deref() == Some(&disc));
                    let Some(c_var) = matched else {
                        self.push(
                            format!("{path}<{disc}>"),
                            format!("removed union variant `{disc}`"),
                        );
                        continue;
                    };
                    self.compare(&format!("{path}<{disc}>"), g_var, c_var);
                } else {
                    let any_compatible = c_variants.iter().any(|c_var| {
                        let mut probe = SchemaCompareCtx {
                            g_defs: self.g_defs,
                            c_defs: self.c_defs,
                            visited: self.visited.clone(),
                            changes: Vec::new(),
                        };
                        probe.compare(&format!("{path}[{idx}]"), g_var, c_var);
                        probe.changes.is_empty()
                    });
                    if !any_compatible {
                        self.push(
                            format!("{path}[{idx}]"),
                            "removed or incompatible union variant",
                        );
                    }
                }
            }
        }
    }
}

fn extract_defs(root: &Value) -> Option<&serde_json::Map<String, Value>> {
    root.get("$defs")
        .or_else(|| root.get("definitions"))
        .and_then(Value::as_object)
}

fn resolve_ref<'a>(
    schema: &'a Value,
    defs: Option<&'a serde_json::Map<String, Value>>,
) -> (&'a Value, Option<&'a str>) {
    let Some(ref_str) = schema.get("$ref").and_then(Value::as_str) else {
        return (schema, None);
    };
    let def_name = ref_str
        .strip_prefix("#/$defs/")
        .or_else(|| ref_str.strip_prefix("#/definitions/"));
    if let (Some(name), Some(map)) = (def_name, defs)
        && let Some(target) = map.get(name)
    {
        return (target, Some(ref_str));
    }
    (schema, Some(ref_str))
}

fn is_unconstrained_schema(schema: &Value) -> bool {
    const ANNOTATION_KEYS: &[&str] = &[
        "description",
        "title",
        "default",
        "$comment",
        "examples",
        "readOnly",
        "writeOnly",
        "deprecated",
    ];

    match schema {
        Value::Bool(true) => true,
        Value::Object(obj) => {
            if obj
                .keys()
                .all(|key| ANNOTATION_KEYS.contains(&key.as_str()))
            {
                return true;
            }
            obj.get("anyOf")
                .and_then(Value::as_array)
                .is_some_and(|branches| {
                    obj.keys()
                        .all(|key| key == "anyOf" || ANNOTATION_KEYS.contains(&key.as_str()))
                        && branches.iter().any(is_unconstrained_schema)
                })
        }
        _ => false,
    }
}

fn unwrap_nullable_union(schema: &Value) -> Option<&Value> {
    let branches = schema
        .get("anyOf")
        .or_else(|| schema.get("oneOf"))
        .and_then(Value::as_array)?;
    if branches.len() != 2 {
        return None;
    }
    if is_null_schema(&branches[0]) && !is_null_schema(&branches[1]) {
        Some(&branches[1])
    } else if is_null_schema(&branches[1]) && !is_null_schema(&branches[0]) {
        Some(&branches[0])
    } else {
        None
    }
}

fn is_null_schema(schema: &Value) -> bool {
    schema.get("type").and_then(Value::as_str) == Some("null")
}

fn schema_types(schema: &Value) -> Option<BTreeSet<String>> {
    match schema.get("type") {
        Some(Value::String(ty)) => Some(BTreeSet::from([ty.clone()])),
        Some(Value::Array(arr)) => {
            let set: BTreeSet<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            (!set.is_empty()).then_some(set)
        }
        _ => None,
    }
}

fn current_allows_literal(current: &Value, expected: &Value) -> bool {
    if is_unconstrained_schema(current) {
        return true;
    }
    if current.get("const") == Some(expected) {
        return true;
    }
    if let Some(enum_arr) = current.get("enum").and_then(Value::as_array)
        && enum_arr.contains(expected)
    {
        return true;
    }
    if let Some(branches) = current
        .get("oneOf")
        .or_else(|| current.get("anyOf"))
        .and_then(Value::as_array)
    {
        return branches
            .iter()
            .any(|branch| current_allows_literal(branch, expected));
    }
    false
}

fn current_allows_unconstrained_type(current: &Value, ty: &str) -> bool {
    if is_unconstrained_schema(current) {
        return true;
    }
    if current.get("enum").is_none()
        && current.get("const").is_none()
        && schema_types(current).is_some_and(|types| types.contains(ty))
    {
        return true;
    }
    if let Some(branches) = current
        .get("oneOf")
        .or_else(|| current.get("anyOf"))
        .and_then(Value::as_array)
    {
        return branches
            .iter()
            .any(|branch| current_allows_unconstrained_type(branch, ty));
    }
    false
}

fn union_variant_discriminator(variant: &Value) -> Option<String> {
    if let Some(const_val) = variant.get("const") {
        return Some(format!("const:{const_val}"));
    }
    if let Some(enum_arr) = variant.get("enum").and_then(Value::as_array)
        && enum_arr.len() == 1
    {
        return Some(format!("const:{}", enum_arr[0]));
    }
    if let Some(props) = variant.get("properties").and_then(Value::as_object)
        && let Some(type_prop) = props.get("type")
    {
        if let Some(tag) = type_prop.get("const").and_then(Value::as_str) {
            return Some(format!("tag:{tag}"));
        }
        if let Some(arr) = type_prop.get("enum").and_then(Value::as_array)
            && arr.len() == 1
            && let Some(tag) = arr[0].as_str()
        {
            return Some(format!("tag:{tag}"));
        }
    }
    None
}

fn assert_tolerates_unknown<T: DeserializeOwned>(name: &str, mut value: Value) {
    let obj = value
        .as_object_mut()
        .expect("test fixture must be a JSON object");
    _ = obj.insert(
        "_future_unknown_field".into(),
        json!({ "nested": [1, "two", true] }),
    );
    let result = serde_json::from_value::<T>(value);
    assert!(
        result.is_ok(),
        "DTO `{name}` rejected unknown field: {:?}",
        result.err()
    );
}
