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
    /// Optional inline trigger prefix (for example `"$"`) that activates completion and prompt
    /// invocation in interactive frontends.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inline_trigger: Option<String>,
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
    /// Render the output as host-presented Markdown (a scrollable inline info overlay in the
    /// interactive TUI without modifying the transcript, or Markdown output in headless hosts).
    #[default]
    Markdown,
    /// Render the output as a plain system notice in the transcript.
    System,
    /// Submit the output as a user prompt to the agent.
    Prompt,
    /// Dispatch `content` as a slash command (must start with `/`).
    Command,
    /// Execute a host keymap action by canonical identifier (for example `"toggle-expand"`).
    Action,
    /// No-op success without modifying the transcript or opening an overlay.
    None,
}

/// Snapshot of the active session's context window utilization and message breakdown.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
pub struct SessionContextSnapshot {
    /// Active wire model identifier.
    pub model: String,
    /// Human-readable display name for the active model, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_display_name: Option<String>,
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

/// Signed difference between provider-reported context usage and summed local token estimates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextUsageDelta {
    /// Provider reported more tokens than the summed local estimates.
    Positive(u64),
    /// Provider reported fewer tokens than the summed local estimates.
    Negative(u64),
}

impl ContextUsageDelta {
    /// Computes the signed delta between `reported` and `estimated` token counts, or `None` when
    /// they match exactly.
    #[must_use]
    pub const fn between(reported: u64, estimated: u64) -> Option<Self> {
        if reported > estimated {
            Some(Self::Positive(reported - estimated))
        } else if reported < estimated {
            Some(Self::Negative(estimated - reported))
        } else {
            None
        }
    }

    /// Returns `'+'` for a positive delta or `'-'` for a negative delta.
    #[must_use]
    pub const fn sign(self) -> char {
        match self {
            Self::Positive(_) => '+',
            Self::Negative(_) => '-',
        }
    }

    /// Returns the absolute token difference.
    #[must_use]
    pub const fn magnitude(self) -> u64 {
        match self {
            Self::Positive(tokens) | Self::Negative(tokens) => tokens,
        }
    }
}

/// Pure derived totals and reconciliation metrics computed from a [`SessionContextSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconciledSessionContext {
    /// Effective instruction tokens (granular `instructions_tokens` when any granular system
    /// breakdown field is populated, otherwise legacy `system_tokens`).
    pub instructions_tokens: u64,
    /// Effective total system prompt tokens (sum of granular system breakdown fields when any is
    /// populated, otherwise legacy `system_tokens`).
    pub system_tokens: u64,
    /// Sum of all local category token estimates, including attachments.
    pub estimated_used: u64,
    /// Effective total context tokens (`latest_context_tokens` when reported, otherwise
    /// `estimated_used`).
    pub used: u64,
    /// Whether `used` comes from a provider-reported `latest_context_tokens` value.
    pub is_provider_reported: bool,
    /// Signed difference between `used` and `estimated_used` when provider usage is reported and
    /// differs from the local estimate.
    pub provider_delta: Option<ContextUsageDelta>,
    /// Positive context window size in tokens, or `None` when unknown or zero.
    pub window: Option<u64>,
    /// Denominator for category percentage shares (`window` when known, otherwise `used`).
    pub share_denom: u64,
    /// Remaining free tokens in the context window, or `None` when the window is unknown.
    pub free: Option<u64>,
    /// Tokens by which `used` exceeds `window`, or `0` when within the window or unknown.
    pub window_overage: u64,
}

impl SessionContextSnapshot {
    /// Returns the human-readable model label, preferring a non-empty trimmed
    /// [`Self::model_display_name`] and falling back to [`Self::model`].
    #[must_use]
    pub fn model_display_label(&self) -> &str {
        self.model_display_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.model)
    }

    /// Reconciles local category token estimates against provider-reported context usage and
    /// window size.
    #[must_use]
    pub fn reconcile(&self) -> ReconciledSessionContext {
        let has_granular_system =
            self.instructions_tokens > 0 || self.skills_tokens > 0 || self.mcp_index_tokens > 0;
        let instructions_tokens = if has_granular_system {
            self.instructions_tokens
        } else {
            self.system_tokens
        };
        let system_tokens = if has_granular_system {
            self.instructions_tokens
                .saturating_add(self.skills_tokens)
                .saturating_add(self.mcp_index_tokens)
        } else {
            self.system_tokens
        };
        let estimated_used = system_tokens
            .saturating_add(self.tool_schema_tokens)
            .saturating_add(self.compaction_summary_tokens)
            .saturating_add(self.user_tokens)
            .saturating_add(self.assistant_tokens)
            .saturating_add(self.tool_output_tokens)
            .saturating_add(self.reasoning_tokens)
            .saturating_add(self.attachment_tokens);
        let is_provider_reported = self.latest_context_tokens > 0;
        let (used, provider_delta) = if is_provider_reported {
            (
                self.latest_context_tokens,
                ContextUsageDelta::between(self.latest_context_tokens, estimated_used),
            )
        } else {
            (estimated_used, None)
        };
        let window = self.context_window.filter(|&w| w > 0);
        let share_denom = window.unwrap_or(used);
        let free = window.map(|w| w.saturating_sub(used));
        let window_overage = window.map_or(0, |w| used.saturating_sub(w));

        ReconciledSessionContext {
            instructions_tokens,
            system_tokens,
            estimated_used,
            used,
            is_provider_reported,
            provider_delta,
            window,
            share_denom,
            free,
            window_overage,
        }
    }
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
    /// Optional frontend render context matching [`crate::tui::RenderContextInput`].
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
    /// Context tags introduced into the session when [`Self::mode`] is
    /// [`PluginCommandOutputMode::Prompt`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_tags: Vec<String>,
}
