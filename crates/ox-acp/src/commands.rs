//! ACP `available_commands_update` wire DTOs and headless slash-command helpers.

use std::future::Future;

use ox_core::client::format_reasoning_effort_unsupported;
use ox_core::commands::{HeadlessCommandCatalog, collect_plugin_commands};
use ox_core::context::SessionContextSnapshot;
use ox_core::message::{ContentBlock, Message, MessageDisplay};
use ox_core::permissions::SessionMode;
use ox_core::plugin::PluginCommandContext;
use serde::Serialize;
use serde_json::{Value, json};

use crate::AcpSession;
use crate::config::build_thought_level_config_option;

/// Single command entry advertised inside ACP `available_commands_update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AvailableCommand {
    pub(crate) name: String,
    pub(crate) description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) input: Option<AvailableCommandInput>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub(crate) meta: Option<AvailableCommandMeta>,
}

/// Optional argument hint advertised on an [`AvailableCommand`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AvailableCommandInput {
    pub(crate) hint: String,
}

/// Structured command metadata advertised under `_meta` on an [`AvailableCommand`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AvailableCommandMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) plugin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) command: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) requires_args: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) inline_trigger: Option<String>,
}

/// Converts a deterministic [`HeadlessCommandCatalog`] into ACP `availableCommands` wire entries.
#[must_use]
pub(crate) fn available_commands_from_catalog(
    catalog: &HeadlessCommandCatalog,
) -> Vec<AvailableCommand> {
    catalog
        .specs()
        .into_iter()
        .map(|spec| {
            let plugin_target = spec.plugin_target();
            let meta =
                (plugin_target.is_some() || spec.requires_args || spec.inline_trigger.is_some())
                    .then(|| AvailableCommandMeta {
                        plugin: plugin_target.map(|target| target.plugin.clone()),
                        command: plugin_target.map(|target| target.command.clone()),
                        requires_args: spec.requires_args,
                        inline_trigger: spec.inline_trigger.clone(),
                    });
            AvailableCommand {
                name: spec.name.clone(),
                description: spec.description.clone(),
                input: spec
                    .usage
                    .as_ref()
                    .map(|hint| AvailableCommandInput { hint: hint.clone() }),
                meta,
            }
        })
        .collect()
}

/// Builds an ACP `available_commands_update` notification payload.
#[must_use]
pub(crate) fn build_available_commands_update(available_commands: &[AvailableCommand]) -> Value {
    json!({
        "sessionUpdate": "available_commands_update",
        "availableCommands": available_commands,
    })
}

/// Builds the live [`HeadlessCommandCatalog`] and ACP `available_commands_update` wire payload
/// for `session` without holding `&AcpSession` across `.await`.
pub(crate) fn build_session_commands(
    session: &AcpSession,
) -> impl Future<Output = (HeadlessCommandCatalog, Value)> + Send + 'static {
    let has_doctor = session.doctor_runner().is_some();
    let plugins = session.agent().plugins().cloned();
    async move {
        let plugin_commands = match plugins.as_deref() {
            Some(plugins) => collect_plugin_commands(plugins).await,
            None => Vec::new(),
        };
        let catalog = HeadlessCommandCatalog::build(has_doctor, &plugin_commands);
        let available = available_commands_from_catalog(&catalog);
        let update = build_available_commands_update(&available);
        (catalog, update)
    }
}

/// Returns the leading text block of `message` if it begins with text.
#[must_use]
pub(crate) fn leading_prompt_text(message: &Message) -> Option<&str> {
    match message.content.first() {
        Some(ContentBlock::Text { text }) => Some(text.as_str()),
        _ => None,
    }
}

/// Replaces the leading text block of `message` with `replacement` while preserving any trailing
/// attachment or resource blocks intact.
pub(crate) fn replace_leading_text(message: &mut Message, replacement: String) {
    if message.display.is_none() {
        message.display = Some(Box::new(MessageDisplay::UserPrompt {
            content: message.content.clone(),
        }));
    }
    if let Some(ContentBlock::Text { text }) = message.content.first_mut() {
        *text = replacement;
    } else {
        message
            .content
            .insert(0, ContentBlock::Text { text: replacement });
    }
}

/// Formats the current session mode and available mode names for `/mode` without arguments.
#[must_use]
pub(crate) fn format_mode_status(session: &AcpSession) -> String {
    let agent = session.agent();
    let current = agent.session_mode().as_str();
    let available = SessionMode::available(agent.hooks().has_permission_classifier())
        .iter()
        .map(|mode| {
            let mode_name = mode.as_str();
            format!("`{mode_name}`")
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("Current mode: `{current}` (available: {available})")
}

/// Formats the active model and configured model keys for `/model` without arguments.
#[must_use]
pub(crate) fn format_model_status(session: &AcpSession) -> String {
    let active = session
        .active_model_key()
        .unwrap_or_else(|| session.agent().config().model.as_str());
    let Some(resolver) = session.model_resolver() else {
        return format!("Current model: `{active}`");
    };
    let keys: Vec<String> = resolver
        .models()
        .keys()
        .map(|key| format!("`{key}`"))
        .collect();
    if keys.is_empty() {
        format!("Current model: `{active}`")
    } else {
        let available = keys.join(", ");
        format!("Current model: `{active}` (available: {available})")
    }
}

/// Formats the active reasoning effort and supported levels for `/effort` without arguments.
#[must_use]
pub(crate) fn format_effort_status(session: &AcpSession) -> String {
    let Some(thought) = build_thought_level_config_option(
        session.agent(),
        session.model_resolver(),
        session.active_model_key(),
    ) else {
        let model = &session.agent().config().model;
        return format_reasoning_effort_unsupported(model);
    };
    let current = thought.current_value();
    let available = thought
        .option_values()
        .map(|value| format!("`{value}`"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("Current reasoning effort: `{current}` (available: {available})")
}

/// Resolves the provider name for `session`, preferring an explicit override and falling back to
/// the active model's configured provider.
#[must_use]
pub(crate) fn resolve_session_provider(session: &AcpSession) -> Option<String> {
    if let Some(provider) = session.provider() {
        return Some(provider.to_owned());
    }
    let resolver = session.model_resolver()?;
    if let Some(key) = session.active_model_key()
        && let Some(cfg) = resolver.models().get(key)
    {
        return Some(cfg.provider.clone());
    }
    let active_model = &session.agent().config().model;
    resolver
        .models()
        .values()
        .find(|cfg| &cfg.model == active_model)
        .map(|cfg| cfg.provider.clone())
}

/// Resolves the human-readable model display name for `session` from its model resolver or
/// catalog, if known.
#[must_use]
pub(crate) fn resolve_session_model_display_name(session: &AcpSession) -> Option<String> {
    let active_model = &session.agent().config().model;
    match session.model_resolver() {
        Some(resolver) => resolver
            .catalog_model_for(session.active_model_key(), active_model)
            .map(|model| model.display_name().to_owned()),
        None => crate::config::builtin_catalog()
            .get(active_model)
            .map(|model| model.display_name().to_owned()),
    }
}

/// Builds a [`PluginCommandContext`] for plugin slash-command execution over ACP.
#[must_use]
pub(crate) fn build_plugin_command_context(
    session: &AcpSession,
    session_id: &str,
    snapshot: SessionContextSnapshot,
    render: Option<Value>,
) -> PluginCommandContext {
    PluginCommandContext {
        session_id: Some(session_id.to_owned()),
        cwd: Some(session.agent().workdir().to_path_buf()),
        model: Some(session.agent().config().model.clone()),
        provider: resolve_session_provider(session),
        session_context: Some(snapshot),
        render,
    }
}

#[cfg(test)]
mod tests {
    use ox_core::commands::HeadlessCommandCatalog;
    use ox_core::message::{AttachmentSource, ContentBlock, Message, MessageDisplay, Role};
    use ox_core::plugin::{PluginCommand, PluginCommandArg};
    use serde_json::json;

    use super::{available_commands_from_catalog, leading_prompt_text, replace_leading_text};

    #[test]
    fn available_commands_wire_format_omits_leading_slash_and_empty_input() {
        let plugins = vec![(
            "stats".to_owned(),
            vec![
                PluginCommand {
                    name: "summary".to_owned(),
                    description: "Show usage summary".to_owned(),
                    default_keybinding: None,
                    arguments: vec![PluginCommandArg {
                        name: "range".to_owned(),
                        description: None,
                        required: false,
                    }],
                    inline_trigger: None,
                },
                PluginCommand {
                    name: "deploy".to_owned(),
                    description: "Deploy target".to_owned(),
                    default_keybinding: None,
                    arguments: vec![
                        PluginCommandArg {
                            name: "flag".to_owned(),
                            description: None,
                            required: false,
                        },
                        PluginCommandArg {
                            name: "target".to_owned(),
                            description: None,
                            required: true,
                        },
                    ],
                    inline_trigger: None,
                },
            ],
        )];
        let catalog = HeadlessCommandCatalog::build(false, &plugins);
        let commands = available_commands_from_catalog(&catalog);

        let context = commands
            .iter()
            .find(|cmd| cmd.name == "context")
            .expect("context command");
        assert_eq!(
            serde_json::to_value(context).expect("serialize context"),
            json!({
                "name": "context",
                "description": "Show current context window token breakdown"
            })
        );

        let plugin = commands
            .iter()
            .find(|cmd| cmd.name == "stats:summary")
            .expect("plugin command");
        assert_eq!(
            serde_json::to_value(plugin).expect("serialize plugin"),
            json!({
                "name": "stats:summary",
                "description": "Show usage summary",
                "input": { "hint": "[range]" },
                "_meta": { "plugin": "stats", "command": "summary" }
            })
        );

        let required = commands
            .iter()
            .find(|cmd| cmd.name == "stats:deploy")
            .expect("required-arg plugin command");
        assert_eq!(
            serde_json::to_value(required).expect("serialize required plugin"),
            json!({
                "name": "stats:deploy",
                "description": "Deploy target",
                "input": { "hint": "[flag] <target>" },
                "_meta": {
                    "plugin": "stats",
                    "command": "deploy",
                    "requiresArgs": true
                }
            })
        );
        assert!(commands.iter().all(|cmd| !cmd.name.starts_with('/')));
    }

    #[test]
    fn replace_leading_text_preserves_trailing_attachments() {
        let mut message = Message::new(
            Role::User,
            vec![
                ContentBlock::Text {
                    text: "/review check this".to_owned(),
                },
                ContentBlock::Attachment {
                    media_type: "image/png".to_owned(),
                    filename: Some("screen.png".to_owned()),
                    source: AttachmentSource::Base64 {
                        data: "aGVsbG8=".to_owned(),
                    },
                },
            ],
        );

        let original_content = message.content.clone();
        assert_eq!(leading_prompt_text(&message), Some("/review check this"));
        replace_leading_text(&mut message, "Expanded skill prompt".to_owned());

        assert_eq!(
            message.display,
            Some(Box::new(MessageDisplay::UserPrompt {
                content: original_content.clone(),
            }))
        );
        assert_eq!(message.display_content(), original_content.as_slice());
        assert_eq!(
            message.content,
            vec![
                ContentBlock::Text {
                    text: "Expanded skill prompt".to_owned(),
                },
                ContentBlock::Attachment {
                    media_type: "image/png".to_owned(),
                    filename: Some("screen.png".to_owned()),
                    source: AttachmentSource::Base64 {
                        data: "aGVsbG8=".to_owned(),
                    },
                },
            ]
        );

        replace_leading_text(&mut message, "Re-expanded".to_owned());
        assert_eq!(message.display_content(), original_content.as_slice());
    }
}
