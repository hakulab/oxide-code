//! Slash command wire DTOs and runtime command context for the plugin protocol.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::PluginManifest;

/// Argument declaration for a plugin-provided slash command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginCommandArg {
    /// Argument name.
    pub name: String,
    /// Optional human-readable description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether the argument must be supplied when invoking the command.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
}

/// Slash command advertised by a plugin in its [`PluginManifest`] or via `command/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginCommand {
    /// Command name (without leading slash).
    pub name: String,
    /// Short description shown in command palettes or help output.
    pub description: String,
    /// Optional default keybinding hint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_keybinding: Option<String>,
    /// Optional argument declarations accepted by `command/invoke`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<PluginCommandArg>,
}

/// Result returned by a plugin in response to `command/list`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct CommandListResult {
    /// Slash commands currently provided by the plugin.
    #[serde(default)]
    pub commands: Vec<PluginCommand>,
}

/// Parameters sent to a plugin when invoking a slash command via `command/invoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct CommandInvokeParams {
    /// Command name (without leading slash).
    pub name: String,
    /// Raw argument string supplied after the command name.
    #[serde(default)]
    pub args: String,
    /// Runtime session and frontend render context.
    #[serde(default)]
    pub context: PluginCommandContext,
    /// Whether the host trusts `context.cwd` to load project-local state or configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trusted: Option<bool>,
}

/// How the host should present or handle output returned by `command/invoke`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PluginCommandOutputMode {
    /// Render the output as a Markdown message in the transcript.
    #[default]
    Markdown,
    /// Render the output as a plain system notice in the transcript.
    System,
    /// Submit the output as a user prompt to the agent.
    Prompt,
}

/// Snapshot of the active session's context window utilization and message breakdown.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct SessionContextSnapshot {
    /// Active wire model identifier.
    pub model: String,
    /// Active provider name, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Active session identifier, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Configured model context window size in tokens, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Latest provider-reported context fill in tokens.
    #[serde(default)]
    pub latest_context_tokens: u64,
    /// Auto-compaction threshold percentage (`0..=100`), when enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_compact_threshold_pct: Option<u8>,
    /// Effective auto-compaction threshold in tokens, when enabled and context window is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction_threshold_tokens: Option<u64>,
    /// Estimated tokens occupied by the active system prompt.
    #[serde(default)]
    pub system_tokens: u64,
    /// Estimated tokens occupied by instruction sections (`AGENTS.md`, base system prompt, and
    /// other non-skill, non-MCP sections).
    #[serde(default)]
    pub instructions_tokens: u64,
    /// Estimated tokens occupied by the `skills` system prompt section.
    #[serde(default)]
    pub skills_tokens: u64,
    /// Estimated tokens occupied by MCP / tool index system prompt sections.
    #[serde(default)]
    pub mcp_index_tokens: u64,
    /// Estimated tokens occupied by active tool JSON schemas.
    #[serde(default)]
    pub tool_schema_tokens: u64,
    /// Estimated tokens occupied by a leading compaction summary message.
    #[serde(default)]
    pub compaction_summary_tokens: u64,
    /// Estimated tokens occupied by user text turns.
    #[serde(default)]
    pub user_tokens: u64,
    /// Estimated tokens occupied by assistant text and tool call arguments.
    #[serde(default)]
    pub assistant_tokens: u64,
    /// Estimated tokens occupied by tool result outputs.
    #[serde(default)]
    pub tool_output_tokens: u64,
    /// Estimated tokens occupied by reasoning and redacted reasoning blocks.
    #[serde(default)]
    pub reasoning_tokens: u64,
    /// Estimated tokens occupied by multimodal attachments.
    #[serde(default)]
    pub attachment_tokens: u64,
    /// Number of human user turns in the active conversation history.
    #[serde(default)]
    pub user_turns: u64,
    /// Number of assistant messages in the active conversation history.
    #[serde(default)]
    pub assistant_messages: u64,
    /// Number of registered tools exposed to the model.
    #[serde(default)]
    pub tool_count: u64,
    /// Number of deferred tool schemas currently loaded in the session.
    #[serde(default)]
    pub deferred_tools_loaded: u64,
    /// Number of tool result blocks in the active conversation history.
    #[serde(default)]
    pub tool_result_count: u64,
    /// Tool name and estimated token size of the largest tool result in the session, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub largest_tool_output: Option<(String, u64)>,
    /// Cumulative uncached input tokens reported across turns in the active session.
    #[serde(default)]
    pub session_input_tokens: u64,
    /// Cumulative prompt-cache read tokens reported across turns in the active session.
    #[serde(default)]
    pub session_cache_read_tokens: u64,
    /// Cumulative prompt-cache write tokens reported across turns in the active session.
    #[serde(default)]
    pub session_cache_write_tokens: u64,
}

/// Runtime context passed to a plugin when invoking a slash command via `command/invoke`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginCommandContext {
    /// Active session identifier, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Active workspace directory, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Active wire model identifier, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Active provider name, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Optional snapshot of the active session's context window breakdown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_context: Option<SessionContextSnapshot>,
    /// Optional frontend render context (viewport dimensions, glyphs, theme, ANSI palette).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub render: Option<Value>,
}

/// Rendered output returned by a plugin in response to `command/invoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct PluginCommandOutput {
    /// Rendered prompt or text returned by the command.
    pub content: String,
    /// Optional short description of the rendered command output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Presentation or dispatch mode for [`Self::content`] (defaults to `markdown`).
    #[serde(default)]
    pub mode: PluginCommandOutputMode,
    /// Optional opaque frontend view payload rendered by UI hosts when supported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<Value>,
    /// Optional updated plugin manifest when the command modifies managed services, tools,
    /// commands, or prompt sections.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<PluginManifest>,
}
