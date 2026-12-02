//! Provider, model, and workspace configuration with redacted secret handling.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::process::Command;

use crate::client::ReasoningEffort;
use crate::hooks::HookConfig;
use crate::memory::{MemoryConfig, MemoryMode};
use crate::plugin::PluginConfig;

const DEFAULT_AUTH_COMMAND_TIMEOUT_MS: u64 = 30_000;

/// Errors produced while loading or resolving configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// Failed to parse TOML configuration.
    #[error("failed to parse configuration: {0}")]
    Toml(#[from] toml::de::Error),
    /// Failed to read a configuration or manifest file.
    #[error("failed to read configuration file {path}: {source}")]
    ReadFile {
        /// Path to the unreadable file.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Failed to read a configuration or package directory.
    #[error("failed to read configuration directory {path}: {source}")]
    ReadDir {
        /// Path to the unreadable directory.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Failed to parse a specific TOML configuration file.
    #[error("failed to parse configuration file {path}: {source}")]
    ParseFile {
        /// Path to the malformed TOML file.
        path: PathBuf,
        /// Underlying TOML parse error.
        source: toml::de::Error,
    },
    /// A package root attempted to override a top-level scalar setting.
    #[error("package `{package}` cannot set top-level scalar `{field}` in {path}")]
    PackageScalarOverride {
        /// Name of the package root.
        package: String,
        /// Disallowed scalar field name.
        field: &'static str,
        /// File path where the scalar was set.
        path: PathBuf,
    },
    /// Failed to read an API key file.
    #[error("failed to read API key file {path}: {source}")]
    KeyFile {
        /// Path to the unreadable key file.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// `auth_command` was empty.
    #[error("auth_command must contain at least an executable name")]
    EmptyAuthCommand,
    /// Failed to spawn or execute `auth_command`.
    #[error("failed to execute auth_command `{program}`: {source}")]
    AuthCommandSpawn {
        /// Executable name.
        program: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// `auth_command` exited with a non-zero status.
    #[error("auth_command `{program}` exited with status {status}")]
    AuthCommandFailed {
        /// Executable name.
        program: String,
        /// Exit status string.
        status: String,
    },
    /// `auth_command` did not complete before the configured timeout elapsed.
    #[error("auth_command `{program}` timed out after {timeout_ms}ms")]
    AuthCommandTimeout {
        /// Executable name.
        program: String,
        /// Timeout in milliseconds.
        timeout_ms: u64,
    },
    /// `auth_command` produced non-UTF-8 output.
    #[error("auth_command `{program}` produced non-UTF-8 output: {source}")]
    AuthCommandUtf8 {
        /// Executable name.
        program: String,
        /// UTF-8 decoding error.
        source: std::string::FromUtf8Error,
    },
}

/// Wire protocol spoken by a configured provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderWire {
    /// Native Google Gemini HTTP/SSE API.
    Google,
    /// OpenAI-compatible HTTP/SSE API.
    #[serde(rename = "openai", alias = "open-ai")]
    OpenAi,
    /// Anthropic Messages HTTP/SSE API.
    Anthropic,
}

/// Connection, authentication, and TLS settings for a single provider.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// Wire protocol to use when talking to this provider.
    pub wire: ProviderWire,
    /// Optional base URL overriding the wire's default endpoint.
    pub base_url: Option<String>,
    /// Inline API key (redacted in [`fmt::Debug`]).
    pub api_key: Option<String>,
    /// Path to a file containing the API key.
    pub api_key_file: Option<PathBuf>,
    /// Command whose stdout prints a bearer token or API key (args redacted in [`fmt::Debug`]).
    pub auth_command: Option<Vec<String>>,
    /// Additional HTTP headers sent with every request (values redacted in [`fmt::Debug`]).
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
    /// PEM CA certificate files. When non-empty, TLS verifies directly against these roots via
    /// rustls / webpki.
    #[serde(default)]
    pub extra_ca_certs: Vec<PathBuf>,
    /// Disable system and environment HTTP proxies when talking to this provider.
    #[serde(default)]
    pub no_proxy: bool,
    /// Optional per-request HTTP timeout in milliseconds.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Maximum number of retry attempts for transient HTTP or transport errors.
    #[serde(default)]
    pub max_retries: Option<u32>,
    /// Base backoff delay in milliseconds between retry attempts.
    #[serde(default)]
    pub retry_base_delay_ms: Option<u64>,
}

impl ProviderConfig {
    /// Resolves the provider's API key or token from `api_key`, `api_key_file`, or `auth_command`,
    /// trimming surrounding whitespace.
    pub async fn resolve_api_key(&self) -> Result<Option<String>, ConfigError> {
        if let Some(key) = &self.api_key {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }

        if let Some(path) = &self.api_key_file {
            let raw =
                tokio::fs::read_to_string(path)
                    .await
                    .map_err(|source| ConfigError::KeyFile {
                        path: path.clone(),
                        source,
                    })?;
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }

        if let Some(cmd) = &self.auth_command {
            let (program, args) = cmd.split_first().ok_or(ConfigError::EmptyAuthCommand)?;
            let timeout_ms = self.timeout_ms.unwrap_or(DEFAULT_AUTH_COMMAND_TIMEOUT_MS);
            let output = tokio::time::timeout(
                Duration::from_millis(timeout_ms),
                Command::new(program).args(args).kill_on_drop(true).output(),
            )
            .await
            .map_err(|_| ConfigError::AuthCommandTimeout {
                program: program.clone(),
                timeout_ms,
            })?
            .map_err(|source| ConfigError::AuthCommandSpawn {
                program: program.clone(),
                source,
            })?;

            if !output.status.success() {
                return Err(ConfigError::AuthCommandFailed {
                    program: program.clone(),
                    status: output.status.to_string(),
                });
            }

            let stdout = String::from_utf8(output.stdout).map_err(|source| {
                ConfigError::AuthCommandUtf8 {
                    program: program.clone(),
                    source,
                }
            })?;
            let trimmed = stdout.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }

        Ok(None)
    }
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: BTreeMap<&str, &str> = self
            .extra_headers
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        let redacted_auth_command = self.auth_command.as_ref().map(|cmd| {
            if let Some((program, args)) = cmd.split_first() {
                if args.is_empty() {
                    vec![program.as_str()]
                } else {
                    vec![program.as_str(), "[REDACTED]"]
                }
            } else {
                Vec::new()
            }
        });

        f.debug_struct("ProviderConfig")
            .field("wire", &self.wire)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("api_key_file", &self.api_key_file)
            .field("auth_command", &redacted_auth_command)
            .field("extra_headers", &redacted_headers)
            .field("extra_ca_certs", &self.extra_ca_certs)
            .field("no_proxy", &self.no_proxy)
            .field("timeout_ms", &self.timeout_ms)
            .field("max_retries", &self.max_retries)
            .field("retry_base_delay_ms", &self.retry_base_delay_ms)
            .finish()
    }
}

/// Model entry binding a provider name to a wire model identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelConfig {
    /// Key into [`Config::providers`].
    pub provider: String,
    /// Wire-level model identifier.
    pub model: String,
    /// Optional default output token cap.
    pub max_output_tokens: Option<u32>,
    /// Optional default reasoning effort level.
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Default percentage threshold where context usage transitions from ok to warning.
const DEFAULT_CONTEXT_WARN_PCT: u8 = 50;
/// Default percentage threshold where context usage transitions from warning to error.
const DEFAULT_CONTEXT_ERROR_PCT: u8 = 80;

/// Percentage thresholds controlling context usage color tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextThresholds {
    /// Percentage at or above which context usage uses the warning style.
    pub warn_pct: u8,
    /// Percentage at or above which context usage uses the error style.
    pub error_pct: u8,
}

impl Default for ContextThresholds {
    fn default() -> Self {
        Self {
            warn_pct: DEFAULT_CONTEXT_WARN_PCT,
            error_pct: DEFAULT_CONTEXT_ERROR_PCT,
        }
    }
}

/// Built-in or command-backed segment rendered in segment mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusSegment {
    /// Active model identifier.
    Model,
    /// Context token usage with 3-tier color thresholds.
    Context,
    /// Tool expansion indicator (shown only when expanded).
    Expanded,
    /// Active agent status (shown only when busy).
    Status,
    /// Output of an external command rendered as a single segment.
    Command(Vec<String>),
}

/// Configuration for the TUI statusline.
///
/// When `command` is set, its stdout (with ANSI SGR styling) replaces the built-in segment layout.
/// Otherwise, `left` and `right` segments are rendered with clean spacing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLineConfig {
    /// Full external command replacement (`statusline.command`).
    pub command: Option<Vec<String>>,
    /// Left-aligned segments in built-in segment mode.
    #[serde(default = "default_left_segments")]
    pub left: Vec<StatusSegment>,
    /// Right-aligned segments in built-in segment mode.
    #[serde(default = "default_right_segments")]
    pub right: Vec<StatusSegment>,
    /// Percentage thresholds for context usage color tiers.
    #[serde(default)]
    pub context_thresholds: ContextThresholds,
}

impl Default for StatusLineConfig {
    fn default() -> Self {
        Self {
            command: None,
            left: default_left_segments(),
            right: default_right_segments(),
            context_thresholds: ContextThresholds::default(),
        }
    }
}

impl StatusLineConfig {
    /// Creates a statusline configuration that replaces the entire bar with an external command.
    #[must_use]
    pub fn with_command(command: Vec<String>) -> Self {
        Self {
            command: Some(command),
            ..Self::default()
        }
    }

    /// Creates a built-in segment configuration with custom left and right segment lists.
    #[must_use]
    pub const fn with_segments(left: Vec<StatusSegment>, right: Vec<StatusSegment>) -> Self {
        Self {
            command: None,
            left,
            right,
            context_thresholds: ContextThresholds {
                warn_pct: DEFAULT_CONTEXT_WARN_PCT,
                error_pct: DEFAULT_CONTEXT_ERROR_PCT,
            },
        }
    }

    /// Overrides the context usage color thresholds.
    #[must_use]
    pub const fn with_context_thresholds(mut self, thresholds: ContextThresholds) -> Self {
        self.context_thresholds = thresholds;
        self
    }
}

fn default_left_segments() -> Vec<StatusSegment> {
    vec![StatusSegment::Model, StatusSegment::Context]
}

fn default_right_segments() -> Vec<StatusSegment> {
    vec![StatusSegment::Expanded, StatusSegment::Status]
}

/// Named vertical slot rendered in the TUI layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutSlot {
    /// Single-row header bar showing model and workspace info.
    Header,
    /// Scrollable conversation transcript.
    Transcript,
    /// Multi-line prompt input box.
    Input,
    /// Single-row statusline bar.
    Statusline,
    /// Single-row keybinding hints bar.
    Hints,
}

/// Border style for the TUI prompt input box.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputBorderStyle {
    /// Hairline horizontal rules above and below the input area.
    #[default]
    TopBottom,
    /// Full rounded box border.
    Rounded,
    /// Full plain box border.
    Plain,
    /// No border around the input area.
    None,
}

/// Visual style for user, assistant, and thinking messages in the transcript.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageStyle {
    /// Left accent bar (`▎ `) on user and thinking messages, unprefixed assistant prose.
    #[default]
    AccentBar,
    /// Prompt glyph (`❯ `) on user messages, unprefixed assistant prose.
    Prompt,
    /// Classic text prefixes (`you> `, `thinking> `, `ox> `).
    Prefix,
    /// Boxed user messages with unprefixed assistant prose.
    Box,
}

/// Visual style for tool call entries in the transcript.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStyle {
    /// Single-line collapsible summary with an indented gutter when expanded.
    #[default]
    Compact,
    /// Bordered card presentation for tool calls.
    Card,
}

/// Vertical spacing density between transcript entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Density {
    /// No blank lines between entries.
    Compact,
    /// One blank line between entries.
    #[default]
    Normal,
    /// Two blank lines between entries.
    Relaxed,
}

/// Resolved vertical layout and horizontal padding settings for the TUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuiLayoutConfig {
    /// Ordered list of vertical slots to render.
    #[serde(default = "default_layout_slots")]
    pub slots: Vec<LayoutSlot>,
    /// Horizontal padding in terminal columns applied to borderless panes.
    #[serde(default = "default_padding_x")]
    pub padding_x: u16,
}

impl Default for TuiLayoutConfig {
    fn default() -> Self {
        Self {
            slots: default_layout_slots(),
            padding_x: default_padding_x(),
        }
    }
}

/// Resolved prompt input box settings for the TUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuiInputConfig {
    /// Border style around the input box.
    #[serde(default)]
    pub border: InputBorderStyle,
    /// Prompt prefix rendered before the first input line.
    #[serde(default = "default_input_prompt")]
    pub prompt: String,
    /// Muted placeholder text shown when the input buffer is empty.
    #[serde(default = "default_input_placeholder")]
    pub placeholder: String,
    /// Horizontal padding in terminal columns inside the input box.
    #[serde(default = "default_padding_x")]
    pub padding_x: u16,
    /// Minimum visible content rows in the input box.
    #[serde(default = "default_input_min_height")]
    pub min_height: u16,
    /// Maximum visible content rows in the input box.
    #[serde(default = "default_input_max_height")]
    pub max_height: u16,
}

impl Default for TuiInputConfig {
    fn default() -> Self {
        Self {
            border: InputBorderStyle::default(),
            prompt: default_input_prompt(),
            placeholder: default_input_placeholder(),
            padding_x: default_padding_x(),
            min_height: default_input_min_height(),
            max_height: default_input_max_height(),
        }
    }
}

/// Resolved visual chrome settings for the TUI transcript.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuiChromeConfig {
    /// Whether to draw a border around the transcript pane.
    #[serde(default)]
    pub transcript_border: bool,
    /// Visual presentation for conversation messages.
    #[serde(default)]
    pub message_style: MessageStyle,
    /// Visual presentation for tool calls.
    #[serde(default)]
    pub tool_style: ToolStyle,
    /// Vertical spacing density between transcript entries.
    #[serde(default)]
    pub density: Density,
    /// Whether to draw horizontal divider rules between transcript entries.
    #[serde(default)]
    pub show_dividers: bool,
}

/// Preset icon set for [`TuiGlyphsConfig`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlyphPreset {
    /// Clean Unicode box-drawing and geometric symbols.
    #[default]
    Unicode,
    /// Pure 7-bit ASCII symbols for legacy terminals.
    Ascii,
    /// Nerd Font glyphs for patched terminal fonts.
    Nerd,
}

/// Resolved glyph and icon overrides for the TUI transcript and statusline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuiGlyphsConfig {
    /// Base icon preset (`unicode`, `ascii`, or `nerd`).
    #[serde(default)]
    pub preset: GlyphPreset,
    /// Left accent bar prefix for user and thinking messages.
    #[serde(default = "default_glyph_accent_bar")]
    pub accent_bar: String,
    /// Fold marker for collapsed tool calls.
    #[serde(default = "default_glyph_tool_collapsed")]
    pub tool_collapsed: String,
    /// Fold marker for expanded tool calls.
    #[serde(default = "default_glyph_tool_expanded")]
    pub tool_expanded: String,
    /// Status icon for successful tool calls.
    #[serde(default = "default_glyph_tool_ok")]
    pub tool_ok: String,
    /// Status icon for failed tool calls.
    #[serde(default = "default_glyph_tool_error")]
    pub tool_error: String,
    /// Status icon for running tool calls.
    #[serde(default = "default_glyph_tool_running")]
    pub tool_running: String,
    /// Separator placed between statusline and header segments.
    #[serde(default = "default_glyph_status_separator")]
    pub status_separator: String,
}

impl Default for TuiGlyphsConfig {
    fn default() -> Self {
        Self::from_preset(GlyphPreset::Unicode)
    }
}

impl TuiGlyphsConfig {
    /// Constructs a [`TuiGlyphsConfig`] populated with all icons for `preset`.
    #[must_use]
    pub fn from_preset(preset: GlyphPreset) -> Self {
        match preset {
            GlyphPreset::Unicode => Self {
                preset,
                accent_bar: default_glyph_accent_bar(),
                tool_collapsed: default_glyph_tool_collapsed(),
                tool_expanded: default_glyph_tool_expanded(),
                tool_ok: default_glyph_tool_ok(),
                tool_error: default_glyph_tool_error(),
                tool_running: default_glyph_tool_running(),
                status_separator: default_glyph_status_separator(),
            },

            GlyphPreset::Ascii => Self {
                preset,
                accent_bar: "| ".to_owned(),
                tool_collapsed: ">".to_owned(),
                tool_expanded: "v".to_owned(),
                tool_ok: "+".to_owned(),
                tool_error: "x".to_owned(),
                tool_running: "...".to_owned(),
                status_separator: " | ".to_owned(),
            },

            GlyphPreset::Nerd => Self {
                preset,
                accent_bar: "▎ ".to_owned(),
                tool_collapsed: "\u{f054}".to_owned(),
                tool_expanded: "\u{f078}".to_owned(),
                tool_ok: "\u{f00c}".to_owned(),
                tool_error: "\u{f00d}".to_owned(),
                tool_running: "\u{f110}".to_owned(),
                status_separator: " \u{e0b1} ".to_owned(),
            },
        }
    }
}

/// Resolved declarative TUI layout, input, chrome, and glyph configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TuiConfig {
    /// Vertical slot ordering and horizontal padding.
    #[serde(default)]
    pub layout: TuiLayoutConfig,
    /// Prompt input box appearance and sizing.
    #[serde(default)]
    pub input: TuiInputConfig,
    /// Transcript chrome and message presentation.
    #[serde(default)]
    pub chrome: TuiChromeConfig,
    /// Configurable UI glyphs and separators.
    #[serde(default)]
    pub glyphs: TuiGlyphsConfig,
}

impl TuiConfig {
    /// Applies every set field from `patch` onto `self`.
    pub fn apply(&mut self, patch: &TuiConfigPatch) {
        if let Some(layout) = &patch.layout {
            if let Some(slots) = &layout.slots {
                self.layout.slots.clone_from(slots);
            }
            if let Some(padding_x) = layout.padding_x {
                self.layout.padding_x = padding_x;
            }
        }

        if let Some(input) = &patch.input {
            if let Some(border) = input.border {
                self.input.border = border;
            }
            if let Some(prompt) = &input.prompt {
                self.input.prompt.clone_from(prompt);
            }
            if let Some(placeholder) = &input.placeholder {
                self.input.placeholder.clone_from(placeholder);
            }
            if let Some(padding_x) = input.padding_x {
                self.input.padding_x = padding_x;
            }
            if let Some(min_height) = input.min_height {
                self.input.min_height = min_height;
            }
            if let Some(max_height) = input.max_height {
                self.input.max_height = max_height;
            }
        }

        if let Some(chrome) = &patch.chrome {
            if let Some(transcript_border) = chrome.transcript_border {
                self.chrome.transcript_border = transcript_border;
            }
            if let Some(message_style) = chrome.message_style {
                self.chrome.message_style = message_style;
            }
            if let Some(tool_style) = chrome.tool_style {
                self.chrome.tool_style = tool_style;
            }
            if let Some(density) = chrome.density {
                self.chrome.density = density;
            }
            if let Some(show_dividers) = chrome.show_dividers {
                self.chrome.show_dividers = show_dividers;
            }
        }

        if let Some(glyphs) = &patch.glyphs {
            if let Some(preset) = glyphs.preset {
                self.glyphs = TuiGlyphsConfig::from_preset(preset);
            }
            if let Some(accent_bar) = &glyphs.accent_bar {
                self.glyphs.accent_bar.clone_from(accent_bar);
            }
            if let Some(tool_collapsed) = &glyphs.tool_collapsed {
                self.glyphs.tool_collapsed.clone_from(tool_collapsed);
            }
            if let Some(tool_expanded) = &glyphs.tool_expanded {
                self.glyphs.tool_expanded.clone_from(tool_expanded);
            }
            if let Some(tool_ok) = &glyphs.tool_ok {
                self.glyphs.tool_ok.clone_from(tool_ok);
            }
            if let Some(tool_error) = &glyphs.tool_error {
                self.glyphs.tool_error.clone_from(tool_error);
            }
            if let Some(tool_running) = &glyphs.tool_running {
                self.glyphs.tool_running.clone_from(tool_running);
            }
            if let Some(status_separator) = &glyphs.status_separator {
                self.glyphs.status_separator.clone_from(status_separator);
            }
        }
    }
}

/// Partial override for [`TuiLayoutConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiLayoutPatch {
    /// Override for vertical slot ordering.
    pub slots: Option<Vec<LayoutSlot>>,
    /// Override for horizontal padding.
    pub padding_x: Option<u16>,
}

/// Partial override for [`TuiInputConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiInputPatch {
    /// Override for input box border style.
    pub border: Option<InputBorderStyle>,
    /// Override for input prompt prefix.
    pub prompt: Option<String>,
    /// Override for input placeholder text.
    pub placeholder: Option<String>,
    /// Override for input horizontal padding.
    pub padding_x: Option<u16>,
    /// Override for minimum input height.
    pub min_height: Option<u16>,
    /// Override for maximum input height.
    pub max_height: Option<u16>,
}

/// Partial override for [`TuiChromeConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiChromePatch {
    /// Override for transcript border visibility.
    pub transcript_border: Option<bool>,
    /// Override for conversation message style.
    pub message_style: Option<MessageStyle>,
    /// Override for tool call presentation style.
    pub tool_style: Option<ToolStyle>,
    /// Override for transcript vertical density.
    pub density: Option<Density>,
    /// Override for divider rules between entries.
    pub show_dividers: Option<bool>,
}

/// Partial override for [`TuiGlyphsConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiGlyphsPatch {
    /// Override for the base icon preset (`unicode`, `ascii`, or `nerd`).
    pub preset: Option<GlyphPreset>,
    /// Override for left accent bar prefix.
    pub accent_bar: Option<String>,
    /// Override for collapsed tool fold marker.
    pub tool_collapsed: Option<String>,
    /// Override for expanded tool fold marker.
    pub tool_expanded: Option<String>,
    /// Override for successful tool status icon.
    pub tool_ok: Option<String>,
    /// Override for failed tool status icon.
    pub tool_error: Option<String>,
    /// Override for running tool status icon.
    pub tool_running: Option<String>,
    /// Override for statusline and header segment separator.
    pub status_separator: Option<String>,
}

/// Partial override for [`TuiConfig`], used in theme files and layered user configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiConfigPatch {
    /// Partial layout overrides (`[tui.layout]`).
    pub layout: Option<TuiLayoutPatch>,
    /// Partial input overrides (`[tui.input]`).
    pub input: Option<TuiInputPatch>,
    /// Partial chrome overrides (`[tui.chrome]`).
    pub chrome: Option<TuiChromePatch>,
    /// Partial glyph overrides (`[tui.glyphs]`).
    pub glyphs: Option<TuiGlyphsPatch>,
}

impl TuiConfigPatch {
    /// Returns `true` when no override field is set.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.layout.is_none()
            && self.input.is_none()
            && self.chrome.is_none()
            && self.glyphs.is_none()
    }

    /// Merges `overlay` onto `self`, letting any `Some` field in `overlay` win.
    pub fn merge(&mut self, overlay: Self) {
        if let Some(overlay_layout) = overlay.layout {
            let target = self.layout.get_or_insert_with(TuiLayoutPatch::default);
            if overlay_layout.slots.is_some() {
                target.slots = overlay_layout.slots;
            }
            if overlay_layout.padding_x.is_some() {
                target.padding_x = overlay_layout.padding_x;
            }
        }

        if let Some(overlay_input) = overlay.input {
            let target = self.input.get_or_insert_with(TuiInputPatch::default);
            if overlay_input.border.is_some() {
                target.border = overlay_input.border;
            }
            if overlay_input.prompt.is_some() {
                target.prompt = overlay_input.prompt;
            }
            if overlay_input.placeholder.is_some() {
                target.placeholder = overlay_input.placeholder;
            }
            if overlay_input.padding_x.is_some() {
                target.padding_x = overlay_input.padding_x;
            }
            if overlay_input.min_height.is_some() {
                target.min_height = overlay_input.min_height;
            }
            if overlay_input.max_height.is_some() {
                target.max_height = overlay_input.max_height;
            }
        }

        if let Some(overlay_chrome) = overlay.chrome {
            let target = self.chrome.get_or_insert_with(TuiChromePatch::default);
            if overlay_chrome.transcript_border.is_some() {
                target.transcript_border = overlay_chrome.transcript_border;
            }
            if overlay_chrome.message_style.is_some() {
                target.message_style = overlay_chrome.message_style;
            }
            if overlay_chrome.tool_style.is_some() {
                target.tool_style = overlay_chrome.tool_style;
            }
            if overlay_chrome.density.is_some() {
                target.density = overlay_chrome.density;
            }
            if overlay_chrome.show_dividers.is_some() {
                target.show_dividers = overlay_chrome.show_dividers;
            }
        }

        if let Some(overlay_glyphs) = overlay.glyphs {
            let target = self.glyphs.get_or_insert_with(TuiGlyphsPatch::default);
            if overlay_glyphs.preset.is_some() {
                target.preset = overlay_glyphs.preset;
            }
            if overlay_glyphs.accent_bar.is_some() {
                target.accent_bar = overlay_glyphs.accent_bar;
            }
            if overlay_glyphs.tool_collapsed.is_some() {
                target.tool_collapsed = overlay_glyphs.tool_collapsed;
            }
            if overlay_glyphs.tool_expanded.is_some() {
                target.tool_expanded = overlay_glyphs.tool_expanded;
            }
            if overlay_glyphs.tool_ok.is_some() {
                target.tool_ok = overlay_glyphs.tool_ok;
            }
            if overlay_glyphs.tool_error.is_some() {
                target.tool_error = overlay_glyphs.tool_error;
            }
            if overlay_glyphs.tool_running.is_some() {
                target.tool_running = overlay_glyphs.tool_running;
            }
            if overlay_glyphs.status_separator.is_some() {
                target.status_separator = overlay_glyphs.status_separator;
            }
        }
    }

    /// Resolves this patch onto [`TuiConfig::default`].
    #[must_use]
    pub fn resolve(&self) -> TuiConfig {
        let mut config = TuiConfig::default();
        config.apply(self);
        config
    }
}

fn default_layout_slots() -> Vec<LayoutSlot> {
    vec![
        LayoutSlot::Transcript,
        LayoutSlot::Input,
        LayoutSlot::Statusline,
    ]
}

const fn default_padding_x() -> u16 {
    1
}

fn default_input_prompt() -> String {
    "❯ ".to_owned()
}

fn default_input_placeholder() -> String {
    "Ask anything... (/help)".to_owned()
}

const fn default_input_min_height() -> u16 {
    1
}

const fn default_input_max_height() -> u16 {
    6
}

fn default_glyph_accent_bar() -> String {
    "▎ ".to_owned()
}

fn default_glyph_tool_collapsed() -> String {
    "▸".to_owned()
}

fn default_glyph_tool_expanded() -> String {
    "▾".to_owned()
}

fn default_glyph_tool_ok() -> String {
    "✓".to_owned()
}

fn default_glyph_tool_error() -> String {
    "✗".to_owned()
}

fn default_glyph_tool_running() -> String {
    "⋯".to_owned()
}

fn default_glyph_status_separator() -> String {
    " · ".to_owned()
}

/// Top-level `oxide-code` configuration.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// Named provider definitions.
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Named model definitions.
    #[serde(default)]
    pub models: BTreeMap<String, ModelConfig>,
    /// User-defined named profiles (for example `flagship`, `standard`, or `mini`) mapping to a
    /// model alias or ID.
    #[serde(default)]
    pub profiles: BTreeMap<String, String>,
    /// Optional default model key into [`Config::models`].
    pub default_model: Option<String>,
    /// Optional TUI theme name (built-in palette) or path to a TOML theme file.
    pub theme: Option<String>,
    /// Declarative TUI layout, input, chrome, and glyph overrides (`[tui]` in `config.toml`).
    #[serde(default)]
    pub tui: TuiConfigPatch,
    /// TUI statusline configuration (`[statusline]` in `config.toml`).
    #[serde(default)]
    pub statusline: StatusLineConfig,
    /// Optional out-of-process command hooks.
    #[serde(default)]
    pub hooks: Vec<HookConfig>,
    /// Optional long-lived stdio JSON-RPC plugins.
    #[serde(default)]
    pub plugins: Vec<PluginConfig>,
    /// Per-project memory directory configuration.
    #[serde(default)]
    pub memory: MemoryConfig,
    /// Optional list of declarative package root directories contributing config, skills, prompts,
    /// hooks, plugins, themes, or instructions.
    #[serde(default, alias = "packages")]
    pub package_roots: Vec<PathBuf>,
}

/// Optional `package.toml` manifest inside a package root directory.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageManifest {
    /// Optional human-readable package name, defaulting to the root directory name.
    pub name: Option<String>,
}

/// Discovered declarative package root and its standard resource locations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageRoot {
    /// Package name from `package.toml` or the root directory name.
    pub name: String,
    /// Configured path to the package root.
    pub root: PathBuf,
    /// Canonicalized path used for symlink-safe deduplication.
    pub canonical_root: PathBuf,
    /// Optional `skills/` directory inside the package root.
    pub skills_dir: Option<PathBuf>,
    /// Optional `prompts/` directory inside the package root.
    pub prompts_dir: Option<PathBuf>,
    /// Optional `AGENTS.md` instructions file inside the package root.
    pub instructions_file: Option<PathBuf>,
    /// Theme files discovered under `themes/<name>.toml`, keyed by file stem.
    pub themes: BTreeMap<String, PathBuf>,
}

/// Result of loading a layered configuration root and any declared package roots.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoadedConfig {
    /// Final merged configuration.
    pub config: Config,
    /// Ordered list of TOML files loaded (lowest to highest precedence).
    pub sources: Vec<PathBuf>,
    /// Discovered package roots in precedence order, deduplicated by canonical path.
    pub package_roots: Vec<PackageRoot>,
    /// Discovered `themes/<name>.toml` files across package roots and the config root.
    pub themes: BTreeMap<String, PathBuf>,
}

impl LoadedConfig {
    /// Resolves a bare theme name against discovered `themes/<name>.toml` files.
    #[must_use]
    pub fn resolve_theme(&self, name: &str) -> Option<&Path> {
        self.themes.get(name).map(PathBuf::as_path)
    }

    /// Returns all discovered `skills/` directories from package roots in precedence order.
    #[must_use]
    pub fn skill_dirs(&self) -> Vec<PathBuf> {
        self.package_roots
            .iter()
            .filter_map(|pkg| pkg.skills_dir.clone())
            .collect()
    }

    /// Returns all discovered `prompts/` directories from package roots in precedence order.
    #[must_use]
    pub fn prompt_dirs(&self) -> Vec<PathBuf> {
        self.package_roots
            .iter()
            .filter_map(|pkg| pkg.prompts_dir.clone())
            .collect()
    }

    /// Returns all discovered `AGENTS.md` files from package roots in precedence order.
    #[must_use]
    pub fn instruction_files(&self) -> Vec<PathBuf> {
        self.package_roots
            .iter()
            .filter_map(|pkg| pkg.instructions_file.clone())
            .collect()
    }
}

#[derive(Debug, Default, Deserialize)]
struct RawMemoryConfig {
    mode: Option<MemoryMode>,
    dir: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
struct RawConfig {
    #[serde(default)]
    providers: BTreeMap<String, ProviderConfig>,
    #[serde(default)]
    models: BTreeMap<String, ModelConfig>,
    #[serde(default)]
    profiles: BTreeMap<String, String>,
    default_model: Option<String>,
    theme: Option<String>,
    tui: Option<TuiConfigPatch>,
    statusline: Option<StatusLineConfig>,
    #[serde(default)]
    hooks: Vec<HookConfig>,
    #[serde(default)]
    plugins: Vec<PluginConfig>,
    memory: Option<RawMemoryConfig>,
    #[serde(default, alias = "packages")]
    package_roots: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct ProfileFile {
    model: String,
}

impl Config {
    /// Parses a [`Config`] from a TOML string.
    pub fn from_toml(input: &str) -> Result<Self, ConfigError> {
        Ok(toml::from_str(input)?)
    }

    /// Merges `overlay` on top of `self` with deterministic precedence:
    ///
    /// - Map entries (`providers`, `models`, `profiles`) are inserted / overridden by key.
    /// - Lists (`hooks`, `plugins`, `package_roots`) append overlay items in order.
    /// - Top-level scalars (`default_model`, `theme`) override when `Some` and non-empty.
    /// - `memory` overrides `dir` when `Some` and `mode` when non-default.
    pub fn merge(&mut self, overlay: Self) {
        self.providers.extend(overlay.providers);
        self.models.extend(overlay.models);
        self.profiles.extend(overlay.profiles);

        if let Some(model) = overlay.default_model.filter(|s| !s.trim().is_empty()) {
            self.default_model = Some(model);
        }
        if let Some(theme) = overlay.theme.filter(|s| !s.trim().is_empty()) {
            self.theme = Some(theme);
        }

        self.hooks.extend(overlay.hooks);
        self.plugins.extend(overlay.plugins);

        if overlay.memory.dir.is_some() {
            self.memory.dir = overlay.memory.dir;
        }
        if overlay.memory.mode != MemoryMode::default() {
            self.memory.mode = overlay.memory.mode;
        }
        if overlay.statusline != StatusLineConfig::default() {
            self.statusline = overlay.statusline;
        }
        if !overlay.tui.is_empty() {
            self.tui.merge(overlay.tui);
        }

        for root in overlay.package_roots {
            if !self.package_roots.contains(&root) {
                self.package_roots.push(root);
            }
        }
    }

    fn merge_raw(&mut self, overlay: RawConfig) {
        self.providers.extend(overlay.providers);
        self.models.extend(overlay.models);
        self.profiles.extend(overlay.profiles);

        if let Some(model) = overlay.default_model.filter(|s| !s.trim().is_empty()) {
            self.default_model = Some(model);
        }
        if let Some(theme) = overlay.theme.filter(|s| !s.trim().is_empty()) {
            self.theme = Some(theme);
        }

        self.hooks.extend(overlay.hooks);
        self.plugins.extend(overlay.plugins);

        if let Some(memory) = overlay.memory {
            if let Some(mode) = memory.mode {
                self.memory.mode = mode;
            }
            if memory.dir.is_some() {
                self.memory.dir = memory.dir;
            }
        }
        if let Some(statusline) = overlay.statusline {
            self.statusline = statusline;
        }
        if let Some(tui) = overlay.tui {
            self.tui.merge(tui);
        }

        for root in overlay.package_roots {
            if !self.package_roots.contains(&root) {
                self.package_roots.push(root);
            }
        }
    }

    /// Loads a config file with sibling `config.d/*.toml`, per-kind directories (`providers/`,
    /// `models/`, `profiles/`, `hooks/`, `plugins/`, `themes/`), and declared `package_roots`.
    ///
    /// Strictly read-only: never creates or mutates files in the config directory, so Nix / Home
    /// Manager read-only symlinks work without wrappers.
    pub fn load_from_file(path: &Path) -> Result<LoadedConfig, ConfigError> {
        let root_dir = path.parent().unwrap_or_else(|| Path::new("."));
        load_layered_root(root_dir, Some(path))
    }

    /// Loads a configuration root directory (for example `$XDG_CONFIG_HOME/ox/`), reading optional
    /// `config.toml`, `config.d/*.toml`, per-kind directories, and any declared `package_roots`.
    ///
    /// Strictly read-only: never creates or mutates files in the config directory.
    pub fn load_from_dir(root: &Path) -> Result<LoadedConfig, ConfigError> {
        let default_file = root.join("config.toml");
        let explicit = path_entry_exists(&default_file).then_some(default_file);
        load_layered_root(root, explicit.as_deref())
    }

    /// Resolves a named profile to its configured model alias or ID, falling back to
    /// [`Config::default_model`] when the profile is not defined.
    #[must_use]
    pub fn resolve_profile(&self, name: &str) -> Option<&str> {
        self.profiles
            .get(name)
            .map(String::as_str)
            .or(self.default_model.as_deref())
    }
}

fn load_layered_root(
    root_dir: &Path,
    config_file: Option<&Path>,
) -> Result<LoadedConfig, ConfigError> {
    let mut user_cfg = Config::default();
    let mut user_sources = Vec::new();
    let mut user_themes = BTreeMap::new();

    if let Some(path) = config_file {
        let parsed: RawConfig = read_toml_file(path)?;
        user_cfg.merge_raw(parsed);
        user_sources.push(path.to_path_buf());
    }

    load_root_fragments(
        root_dir,
        None,
        &mut user_cfg,
        &mut user_sources,
        &mut user_themes,
    )?;

    let mut final_cfg = Config::default();
    let mut all_sources = Vec::new();
    let mut all_themes = BTreeMap::new();
    let mut discovered_packages = Vec::new();
    let mut seen_canonical = BTreeSet::new();

    for raw_pkg_path in &user_cfg.package_roots {
        let resolved = if raw_pkg_path.is_absolute() {
            raw_pkg_path.clone()
        } else {
            root_dir.join(raw_pkg_path)
        };
        let canonical = fs::canonicalize(&resolved).map_err(|source| ConfigError::ReadDir {
            path: resolved.clone(),
            source,
        })?;
        if !seen_canonical.insert(canonical.clone()) {
            continue;
        }

        let pkg = load_package_root(&resolved, canonical, &mut final_cfg, &mut all_sources)?;
        all_themes.extend(pkg.themes.clone());
        discovered_packages.push(pkg);
    }

    final_cfg.merge(user_cfg);
    all_sources.extend(user_sources);
    all_themes.extend(user_themes);

    Ok(LoadedConfig {
        config: final_cfg,
        sources: all_sources,
        package_roots: discovered_packages,
        themes: all_themes,
    })
}

fn load_package_root(
    root: &Path,
    canonical_root: PathBuf,
    target_cfg: &mut Config,
    sources: &mut Vec<PathBuf>,
) -> Result<PackageRoot, ConfigError> {
    let manifest_path = root.join("package.toml");
    let manifest_name = if path_entry_exists(&manifest_path) {
        let manifest: PackageManifest = read_toml_file(&manifest_path)?;
        manifest.name
    } else {
        None
    };

    let name = manifest_name
        .or_else(|| {
            root.file_name()
                .and_then(|s| s.to_str())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| root.display().to_string());

    let pkg_config_path = root.join("config.toml");
    if path_entry_exists(&pkg_config_path) {
        let parsed: RawConfig = read_toml_file(&pkg_config_path)?;
        reject_package_scalars(&name, &pkg_config_path, &parsed)?;
        target_cfg.merge_raw(parsed);
        sources.push(pkg_config_path);
    }

    let mut themes = BTreeMap::new();
    load_root_fragments(root, Some(&name), target_cfg, sources, &mut themes)?;

    let skills_dir = existing_dir(root.join("skills"));
    let prompts_dir = existing_dir(root.join("prompts"));
    let instructions_file = existing_file(root.join("AGENTS.md"));

    Ok(PackageRoot {
        name,
        root: root.to_path_buf(),
        canonical_root,
        skills_dir,
        prompts_dir,
        instructions_file,
        themes,
    })
}

fn load_root_fragments(
    root_dir: &Path,
    package_name: Option<&str>,
    target_cfg: &mut Config,
    sources: &mut Vec<PathBuf>,
    themes: &mut BTreeMap<String, PathBuf>,
) -> Result<(), ConfigError> {
    for path in list_toml_files(&root_dir.join("config.d"))? {
        let parsed: RawConfig = read_toml_file(&path)?;
        if let Some(pkg) = package_name {
            reject_package_scalars(pkg, &path, &parsed)?;
        }
        target_cfg.merge_raw(parsed);
        sources.push(path);
    }

    for (stem, path) in list_named_toml_files(&root_dir.join("providers"))? {
        let provider: ProviderConfig = read_toml_file(&path)?;
        target_cfg.providers.insert(stem, provider);
        sources.push(path);
    }

    for (stem, path) in list_named_toml_files(&root_dir.join("models"))? {
        let model: ModelConfig = read_toml_file(&path)?;
        target_cfg.models.insert(stem, model);
        sources.push(path);
    }

    for (stem, path) in list_named_toml_files(&root_dir.join("profiles"))? {
        let profile: ProfileFile = read_toml_file(&path)?;
        target_cfg.profiles.insert(stem, profile.model);
        sources.push(path);
    }

    for path in list_toml_files(&root_dir.join("hooks"))? {
        let hook: HookConfig = read_toml_file(&path)?;
        target_cfg.hooks.push(hook);
        sources.push(path);
    }

    for path in list_toml_files(&root_dir.join("plugins"))? {
        let plugin: PluginConfig = read_toml_file(&path)?;
        target_cfg.plugins.push(plugin);
        sources.push(path);
    }

    for (stem, path) in list_named_toml_files(&root_dir.join("themes"))? {
        themes.insert(stem, path);
    }

    Ok(())
}

fn reject_package_scalars(package: &str, path: &Path, cfg: &RawConfig) -> Result<(), ConfigError> {
    if cfg.default_model.is_some() {
        return Err(ConfigError::PackageScalarOverride {
            package: package.to_owned(),
            field: "default_model",
            path: path.to_path_buf(),
        });
    }
    if cfg.theme.is_some() {
        return Err(ConfigError::PackageScalarOverride {
            package: package.to_owned(),
            field: "theme",
            path: path.to_path_buf(),
        });
    }
    if cfg.memory.is_some() {
        return Err(ConfigError::PackageScalarOverride {
            package: package.to_owned(),
            field: "memory",
            path: path.to_path_buf(),
        });
    }
    if !cfg.package_roots.is_empty() {
        return Err(ConfigError::PackageScalarOverride {
            package: package.to_owned(),
            field: "package_roots",
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn read_toml_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, ConfigError> {
    let raw = fs::read_to_string(path).map_err(|source| ConfigError::ReadFile {
        path: path.to_path_buf(),
        source,
    })?;
    toml::from_str(&raw).map_err(|source| ConfigError::ParseFile {
        path: path.to_path_buf(),
        source,
    })
}

fn list_toml_files(dir: &Path) -> Result<Vec<PathBuf>, ConfigError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(ConfigError::ReadDir {
                path: dir.to_path_buf(),
                source,
            });
        }
    };

    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| ConfigError::ReadDir {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let is_toml = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"));
        if name.starts_with('.') || !is_toml {
            continue;
        }
        match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => files.push(path),
            Err(source)
                if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) =>
            {
                return Err(ConfigError::ReadFile { path, source });
            }
            Ok(_) | Err(_) => {}
        }
    }
    files.sort();
    Ok(files)
}

fn path_entry_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn list_named_toml_files(dir: &Path) -> Result<Vec<(String, PathBuf)>, ConfigError> {
    let mut named = Vec::new();
    for path in list_toml_files(dir)? {
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            named.push((stem.to_owned(), path));
        }
    }
    Ok(named)
}

fn existing_dir(path: PathBuf) -> Option<PathBuf> {
    path.is_dir().then_some(path)
}

fn existing_file(path: PathBuf) -> Option<PathBuf> {
    path.is_file().then_some(path)
}

#[cfg(test)]
mod tests {
    use indoc::{formatdoc, indoc};
    use tempfile::NamedTempFile;

    use super::*;

    #[tokio::test]
    async fn resolve_api_key_trims_file_contents() {
        let file = NamedTempFile::new().unwrap();
        tokio::fs::write(file.path(), "  my-test-key \n")
            .await
            .unwrap();

        let cfg = ProviderConfig {
            wire: ProviderWire::Google,
            base_url: None,
            api_key: None,
            api_key_file: Some(file.path().to_path_buf()),
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        };

        let key = cfg.resolve_api_key().await.unwrap();
        assert_eq!(key.as_deref(), Some("my-test-key"));
    }

    #[tokio::test]
    async fn resolve_api_key_handles_inline_whitespace_and_missing_file() {
        let mut cfg = ProviderConfig {
            wire: ProviderWire::Google,
            base_url: None,
            api_key: Some("  inline-key \n".into()),
            api_key_file: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        };
        assert_eq!(
            cfg.resolve_api_key().await.unwrap().as_deref(),
            Some("inline-key")
        );

        // Whitespace-only inline key falls through to None when nothing else is configured.
        cfg.api_key = Some("   \t\n ".into());
        assert_eq!(cfg.resolve_api_key().await.unwrap(), None);

        // Whitespace-only key file also falls through to None.
        let empty_file = NamedTempFile::new().unwrap();
        tokio::fs::write(empty_file.path(), "  \n ").await.unwrap();
        cfg.api_key_file = Some(empty_file.path().to_path_buf());
        assert_eq!(cfg.resolve_api_key().await.unwrap(), None);

        // Missing key file returns ConfigError::KeyFile.
        cfg.api_key_file = Some(PathBuf::from("/nonexistent/path/to/api.key"));
        let err = cfg.resolve_api_key().await.unwrap_err();
        assert!(matches!(err, ConfigError::KeyFile { .. }));
    }

    #[tokio::test]
    async fn resolve_api_key_runs_auth_command_and_reports_errors() {
        let base = ProviderConfig {
            wire: ProviderWire::Google,
            base_url: None,
            api_key: None,
            api_key_file: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        };

        let ok_cfg = ProviderConfig {
            auth_command: Some(vec![
                "sh".into(),
                "-c".into(),
                "printf ' cmd-token \\n'".into(),
            ]),
            ..base.clone()
        };
        assert_eq!(
            ok_cfg.resolve_api_key().await.unwrap().as_deref(),
            Some("cmd-token")
        );

        let blank_cfg = ProviderConfig {
            auth_command: Some(vec!["sh".into(), "-c".into(), "printf '   \\n'".into()]),
            ..base.clone()
        };
        assert_eq!(blank_cfg.resolve_api_key().await.unwrap(), None);

        let empty_cfg = ProviderConfig {
            auth_command: Some(Vec::new()),
            ..base.clone()
        };
        assert!(matches!(
            empty_cfg.resolve_api_key().await.unwrap_err(),
            ConfigError::EmptyAuthCommand
        ));

        let spawn_cfg = ProviderConfig {
            auth_command: Some(vec!["/nonexistent/ox-auth-binary".into()]),
            ..base.clone()
        };
        assert!(matches!(
            spawn_cfg.resolve_api_key().await.unwrap_err(),
            ConfigError::AuthCommandSpawn { .. }
        ));

        let fail_cfg = ProviderConfig {
            auth_command: Some(vec!["sh".into(), "-c".into(), "exit 2".into()]),
            ..base.clone()
        };
        assert!(matches!(
            fail_cfg.resolve_api_key().await.unwrap_err(),
            ConfigError::AuthCommandFailed { .. }
        ));

        let utf8_cfg = ProviderConfig {
            auth_command: Some(vec!["sh".into(), "-c".into(), "printf '\\377\\376'".into()]),
            ..base.clone()
        };
        assert!(matches!(
            utf8_cfg.resolve_api_key().await.unwrap_err(),
            ConfigError::AuthCommandUtf8 { .. }
        ));

        let timeout_cfg = ProviderConfig {
            auth_command: Some(vec!["sh".into(), "-c".into(), "sleep 5".into()]),
            timeout_ms: Some(100),
            ..base
        };
        assert!(matches!(
            timeout_cfg.resolve_api_key().await.unwrap_err(),
            ConfigError::AuthCommandTimeout {
                timeout_ms: 100,
                ..
            }
        ));
    }

    #[test]
    fn debug_redacts_secrets() {
        let mut extra_headers = BTreeMap::new();
        extra_headers.insert("Authorization".into(), "Bearer super-secret-token".into());

        let cfg = ProviderConfig {
            wire: ProviderWire::Google,
            base_url: Some("https://example.invalid/v1beta".into()),
            api_key: Some("secret-api-key-value".into()),
            api_key_file: None,
            auth_command: Some(vec![
                "my-auth-helper".into(),
                "--token".into(),
                "super-secret-arg".into(),
            ]),
            extra_headers,
            extra_ca_certs: Vec::new(),
            no_proxy: true,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        };

        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("secret-api-key-value"));
        assert!(!rendered.contains("super-secret-token"));
        assert!(!rendered.contains("super-secret-arg"));
        assert!(rendered.contains("my-auth-helper"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn debug_formats_auth_command_variants() {
        let base = ProviderConfig {
            wire: ProviderWire::Google,
            base_url: None,
            api_key: None,
            api_key_file: None,
            auth_command: None,
            extra_headers: BTreeMap::new(),
            extra_ca_certs: Vec::new(),
            no_proxy: false,
            timeout_ms: None,
            max_retries: None,
            retry_base_delay_ms: None,
        };

        let prog_only = ProviderConfig {
            auth_command: Some(vec!["auth-helper".into()]),
            ..base.clone()
        };
        let rendered = format!("{prog_only:?}");
        assert!(rendered.contains("auth-helper"));
        assert!(!rendered.contains("[REDACTED]"));

        let empty_cmd = ProviderConfig {
            auth_command: Some(Vec::new()),
            ..base
        };
        assert!(format!("{empty_cmd:?}").contains("auth_command: Some([])"));
    }

    #[test]
    fn config_parses_from_toml() {
        let raw = indoc! {r#"
            default_model = "fast"
            theme = "catppuccin-mocha"

            [providers.google]
            wire = "google"
            base_url = "https://generativelanguage.googleapis.com/v1beta"
            no_proxy = true
            timeout_ms = 15000
            max_retries = 3
            retry_base_delay_ms = 500

            [models.fast]
            provider = "google"
            model = "gemini-4-hydrogen"
            max_output_tokens = 4096
            reasoning_effort = "high"

            [profiles]
            flagship = "gemini-4-carbon"
            standard = "gemini-4-neon"
            mini = "gemini-4-hydrogen"

            [[hooks]]
            event = "PreToolUse"
            matcher = "bash"
            command = ["/bin/sh", "-c", "exit 0"]
            timeout_ms = 5000

            [[plugins]]
            name = "demo"
            command = ["/bin/sh", "-c", "exit 0"]
            timeout_ms = 10000
            env = { DEMO_FLAG = "1" }
        "#};

        let cfg = Config::from_toml(raw).unwrap();
        assert_eq!(cfg.default_model.as_deref(), Some("fast"));
        assert_eq!(cfg.theme.as_deref(), Some("catppuccin-mocha"));
        assert_eq!(cfg.providers["google"].wire, ProviderWire::Google);
        assert_eq!(cfg.providers["google"].timeout_ms, Some(15000));
        assert_eq!(cfg.providers["google"].max_retries, Some(3));
        assert_eq!(cfg.providers["google"].retry_base_delay_ms, Some(500));
        assert_eq!(cfg.models["fast"].model, "gemini-4-hydrogen");
        assert_eq!(cfg.models["fast"].max_output_tokens, Some(4096));
        assert_eq!(
            cfg.models["fast"].reasoning_effort,
            Some(ReasoningEffort::High)
        );
        assert_eq!(cfg.resolve_profile("flagship"), Some("gemini-4-carbon"));
        assert_eq!(cfg.resolve_profile("standard"), Some("gemini-4-neon"));
        assert_eq!(cfg.resolve_profile("mini"), Some("gemini-4-hydrogen"));
        assert_eq!(cfg.resolve_profile("missing"), Some("fast"));
        assert_eq!(Config::default().resolve_profile("flagship"), None);
        assert_eq!(cfg.hooks.len(), 1);
        assert_eq!(cfg.hooks[0].event, crate::hooks::HookEvent::PreToolUse);
        assert_eq!(cfg.hooks[0].matcher.as_deref(), Some("bash"));
        assert_eq!(cfg.hooks[0].timeout_ms, Some(5000));
        assert_eq!(cfg.plugins.len(), 1);
        assert_eq!(cfg.plugins[0].name, "demo");
        assert_eq!(cfg.plugins[0].timeout_ms, Some(10000));
        assert_eq!(
            cfg.plugins[0].env.get("DEMO_FLAG").map(String::as_str),
            Some("1")
        );
    }

    #[test]
    fn load_layered_config_with_drop_ins_and_per_kind_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::write(
            root.join("config.toml"),
            indoc! {r#"
                default_model = "base-model"
                theme = "default"

                [memory]
                mode = "global"
            "#},
        )
        .unwrap();

        fs::create_dir_all(root.join("config.d")).unwrap();
        fs::write(
            root.join("config.d/10-override.toml"),
            indoc! {r#"
                default_model = "fast"
                theme = "solarized"

                [memory]
                mode = "local"
                dir = ".ox/custom-memory"
            "#},
        )
        .unwrap();
        // Hidden files and non-toml files are skipped.
        fs::write(
            root.join("config.d/.hidden.toml"),
            "default_model = \"bad\"\n",
        )
        .unwrap();
        fs::write(root.join("config.d/README.md"), "not toml\n").unwrap();

        fs::create_dir_all(root.join("providers")).unwrap();
        fs::write(
            root.join("providers/corp.toml"),
            indoc! {r#"
                wire = "openai"
                base_url = "https://corp.invalid/v1"
                timeout_ms = 20000
            "#},
        )
        .unwrap();

        fs::create_dir_all(root.join("models")).unwrap();
        fs::write(
            root.join("models/fast.toml"),
            indoc! {r#"
                provider = "corp"
                model = "corp-fast-1"
                max_output_tokens = 2048
            "#},
        )
        .unwrap();

        fs::create_dir_all(root.join("profiles")).unwrap();
        fs::write(root.join("profiles/daily.toml"), "model = \"fast\"\n").unwrap();

        fs::create_dir_all(root.join("hooks")).unwrap();
        fs::write(
            root.join("hooks/01-gate.toml"),
            indoc! {r#"
                event = "PreToolUse"
                matcher = "bash"
                command = ["/bin/true"]
            "#},
        )
        .unwrap();

        fs::create_dir_all(root.join("plugins")).unwrap();
        fs::write(
            root.join("plugins/01-mcp.toml"),
            indoc! {r#"
                name = "mcp"
                command = ["ox-plugin-mcp"]
            "#},
        )
        .unwrap();

        fs::create_dir_all(root.join("themes")).unwrap();
        fs::write(root.join("themes/solarized.toml"), "# theme\n").unwrap();

        let loaded = Config::load_from_file(&root.join("config.toml")).unwrap();
        assert_eq!(loaded.config.default_model.as_deref(), Some("fast"));
        assert_eq!(loaded.config.theme.as_deref(), Some("solarized"));
        assert_eq!(loaded.config.memory.mode, MemoryMode::Local);
        assert_eq!(
            loaded.config.memory.dir,
            Some(PathBuf::from(".ox/custom-memory"))
        );
        assert_eq!(loaded.config.providers["corp"].wire, ProviderWire::OpenAi);
        assert_eq!(loaded.config.models["fast"].model, "corp-fast-1");
        assert_eq!(loaded.config.resolve_profile("daily"), Some("fast"));
        assert_eq!(loaded.config.hooks.len(), 1);
        assert_eq!(loaded.config.plugins.len(), 1);
        assert_eq!(
            loaded.resolve_theme("solarized"),
            Some(root.join("themes/solarized.toml").as_path())
        );
        assert_eq!(loaded.resolve_theme("missing"), None);
        assert!(loaded.sources.len() >= 7);
    }

    #[test]
    fn load_from_dir_works_without_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("providers")).unwrap();
        fs::write(root.join("providers/google.toml"), "wire = \"google\"\n").unwrap();

        let loaded = Config::load_from_dir(root).unwrap();
        assert_eq!(loaded.config.providers["google"].wire, ProviderWire::Google);
        assert_eq!(loaded.sources, vec![root.join("providers/google.toml")]);
    }

    #[test]
    fn load_package_roots_precedence_resources_and_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let pkg_a = dir.path().join("pkg-a");
        let pkg_b = dir.path().join("pkg-b");
        let user_root = dir.path().join("user");

        fs::create_dir_all(pkg_a.join("providers")).unwrap();
        fs::create_dir_all(pkg_a.join("skills")).unwrap();
        fs::create_dir_all(pkg_a.join("prompts")).unwrap();
        fs::create_dir_all(pkg_a.join("themes")).unwrap();
        fs::write(pkg_a.join("package.toml"), "name = \"alpha\"\n").unwrap();
        fs::write(
            pkg_a.join("providers/shared.toml"),
            indoc! {r#"
                wire = "google"
                timeout_ms = 1000
            "#},
        )
        .unwrap();
        fs::write(pkg_a.join("AGENTS.md"), "# Alpha instructions\n").unwrap();
        fs::write(pkg_a.join("themes/custom.toml"), "# alpha theme\n").unwrap();

        fs::create_dir_all(pkg_b.join("providers")).unwrap();
        fs::create_dir_all(pkg_b.join("themes")).unwrap();
        fs::write(
            pkg_b.join("providers/shared.toml"),
            indoc! {r#"
                wire = "anthropic"
                timeout_ms = 2000
            "#},
        )
        .unwrap();
        fs::write(pkg_b.join("themes/custom.toml"), "# beta theme\n").unwrap();

        #[cfg(unix)]
        let pkg_a_link = {
            let link = dir.path().join("pkg-a-link");
            std::os::unix::fs::symlink(&pkg_a, &link).unwrap();
            link
        };

        fs::create_dir_all(&user_root).unwrap();
        #[cfg(unix)]
        let packages_toml = formatdoc! {r#"
            package_roots = ["{}", "{}", "{}"]
            default_model = "m1"
        "#, pkg_a.display(), pkg_a_link.display(), pkg_b.display()};
        #[cfg(not(unix))]
        let packages_toml = formatdoc! {r#"
            package_roots = ["{}", "{}"]
            default_model = "m1"
        "#, pkg_a.display(), pkg_b.display()};
        fs::write(user_root.join("config.toml"), packages_toml).unwrap();

        let loaded = Config::load_from_dir(&user_root).unwrap();
        assert_eq!(loaded.package_roots.len(), 2);
        assert_eq!(loaded.package_roots[0].name, "alpha");
        assert_eq!(loaded.package_roots[1].name, "pkg-b");

        // pkg_b overrides pkg_a for shared provider and theme.
        assert_eq!(
            loaded.config.providers["shared"].wire,
            ProviderWire::Anthropic
        );
        assert_eq!(loaded.config.providers["shared"].timeout_ms, Some(2000));
        assert_eq!(
            loaded.resolve_theme("custom"),
            Some(pkg_b.join("themes/custom.toml").as_path())
        );

        assert_eq!(loaded.skill_dirs(), vec![pkg_a.join("skills")]);
        assert_eq!(loaded.prompt_dirs(), vec![pkg_a.join("prompts")]);
        assert_eq!(loaded.instruction_files(), vec![pkg_a.join("AGENTS.md")]);
    }

    #[test]
    fn package_root_rejects_scalar_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("bad-pkg");
        let user_root = dir.path().join("user");
        fs::create_dir_all(&pkg).unwrap();
        fs::create_dir_all(&user_root).unwrap();

        fs::write(pkg.join("config.toml"), "default_model = \"hijack\"\n").unwrap();
        fs::write(
            user_root.join("config.toml"),
            format!("packages = [\"{}\"]\n", pkg.display()),
        )
        .unwrap();

        let err = Config::load_from_dir(&user_root).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::PackageScalarOverride {
                field: "default_model",
                ..
            }
        ));

        fs::write(pkg.join("config.toml"), "theme = \"hijack\"\n").unwrap();
        let err = Config::load_from_dir(&user_root).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::PackageScalarOverride { field: "theme", .. }
        ));

        fs::write(
            pkg.join("config.toml"),
            indoc! {r#"
                [memory]
                mode = "global"
            "#},
        )
        .unwrap();
        let err = Config::load_from_dir(&user_root).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::PackageScalarOverride {
                field: "memory",
                ..
            }
        ));

        fs::write(
            pkg.join("config.toml"),
            "package_roots = [\"/tmp/nested\"]\n",
        )
        .unwrap();
        let err = Config::load_from_dir(&user_root).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::PackageScalarOverride {
                field: "package_roots",
                ..
            }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn load_from_read_only_directory_and_symlinked_config() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("nix-store");
        let ro_root = dir.path().join("ro-ox");
        fs::create_dir_all(&store).unwrap();
        fs::create_dir_all(&ro_root).unwrap();

        let store_cfg = store.join("config.toml");
        fs::write(&store_cfg, "default_model = \"ro-model\"\n").unwrap();
        fs::set_permissions(&store_cfg, fs::Permissions::from_mode(0o444)).unwrap();

        let linked_cfg = ro_root.join("config.toml");
        std::os::unix::fs::symlink(&store_cfg, &linked_cfg).unwrap();
        fs::set_permissions(&ro_root, fs::Permissions::from_mode(0o555)).unwrap();

        let loaded = Config::load_from_file(&linked_cfg).unwrap();
        assert_eq!(loaded.config.default_model.as_deref(), Some("ro-model"));

        // Restore write bit so tempdir cleanup succeeds.
        fs::set_permissions(&ro_root, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&store_cfg, fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn load_reports_missing_and_malformed_files() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        let err = Config::load_from_file(&missing).unwrap_err();
        assert!(matches!(err, ConfigError::ReadFile { .. }));
        assert!(err.to_string().contains(&missing.display().to_string()));

        let bad = dir.path().join("bad.toml");
        fs::write(&bad, "default_model = [unclosed\n").unwrap();
        let err = Config::load_from_file(&bad).unwrap_err();
        assert!(matches!(err, ConfigError::ParseFile { .. }));
        assert!(err.to_string().contains(&bad.display().to_string()));
    }

    #[test]
    fn load_drop_ins_respect_lexicographical_order_and_skip_non_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("config.d/subdir.toml")).unwrap();
        fs::write(
            root.join("config.d/02-second.toml"),
            "default_model = \"second\"\n",
        )
        .unwrap();
        fs::write(
            root.join("config.d/01-first.toml"),
            "default_model = \"first\"\n",
        )
        .unwrap();

        fs::create_dir_all(root.join("hooks")).unwrap();
        fs::write(
            root.join("hooks/02-second.toml"),
            indoc! {r#"
                event = "PostToolUse"
                command = ["/bin/true"]
            "#},
        )
        .unwrap();
        fs::write(
            root.join("hooks/01-first.toml"),
            indoc! {r#"
                event = "PreToolUse"
                command = ["/bin/true"]
            "#},
        )
        .unwrap();

        let loaded = Config::load_from_dir(root).unwrap();
        assert_eq!(loaded.config.default_model.as_deref(), Some("second"));
        assert_eq!(
            loaded.sources,
            vec![
                root.join("config.d/01-first.toml"),
                root.join("config.d/02-second.toml"),
                root.join("hooks/01-first.toml"),
                root.join("hooks/02-second.toml"),
            ]
        );
        assert_eq!(loaded.config.hooks.len(), 2);

        // Dangling symlinks in fragment directories surface ConfigError::ReadFile.
        #[cfg(unix)]
        {
            let broken = root.join("config.d/03-broken.toml");
            std::os::unix::fs::symlink(root.join("does-not-exist.toml"), &broken).unwrap();
            let err = Config::load_from_dir(root).unwrap_err();
            assert!(matches!(err, ConfigError::ReadFile { .. }));
            assert!(err.to_string().contains("03-broken.toml"));
            fs::remove_file(&broken).unwrap();
        }

        // Non-directory fragment path returns ConfigError::ReadDir.
        fs::write(root.join("providers"), "not a dir\n").unwrap();
        let err = Config::load_from_dir(root).unwrap_err();
        assert!(matches!(err, ConfigError::ReadDir { .. }));
        assert!(err.to_string().contains("providers"));
    }

    #[test]
    fn merge_preserves_non_empty_scalars_and_allows_global_memory_override() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::write(
            root.join("config.toml"),
            indoc! {r#"
                default_model = "primary"
                theme = "catppuccin-mocha"

                [memory]
                mode = "local"
            "#},
        )
        .unwrap();
        fs::create_dir_all(root.join("config.d")).unwrap();
        fs::write(
            root.join("config.d/10-override.toml"),
            indoc! {r#"
                default_model = "   "
                theme = ""

                [memory]
                mode = "global"
            "#},
        )
        .unwrap();

        let loaded = Config::load_from_dir(root).unwrap();
        assert_eq!(loaded.config.default_model.as_deref(), Some("primary"));
        assert_eq!(loaded.config.theme.as_deref(), Some("catppuccin-mocha"));
        assert_eq!(loaded.config.memory.mode, MemoryMode::Global);
    }

    #[test]
    fn load_package_roots_supports_relative_paths_and_valid_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg-rel");
        let user_root = dir.path().join("user");
        fs::create_dir_all(pkg.join("config.d")).unwrap();
        fs::create_dir_all(&user_root).unwrap();

        fs::write(
            pkg.join("config.toml"),
            indoc! {r#"
                [providers.rel]
                wire = "openai"
            "#},
        )
        .unwrap();
        fs::write(
            user_root.join("config.toml"),
            "package_roots = [\"../pkg-rel\"]\n",
        )
        .unwrap();

        let loaded = Config::load_from_dir(&user_root).unwrap();
        assert_eq!(loaded.package_roots.len(), 1);
        assert_eq!(loaded.config.providers["rel"].wire, ProviderWire::OpenAi);
        assert!(
            loaded
                .sources
                .iter()
                .any(|p| p.ends_with("pkg-rel/config.toml"))
        );

        // Package config.d drop-ins must also reject top-level scalars.
        let bad_drop_in = pkg.join("config.d/01-bad.toml");
        fs::write(&bad_drop_in, "theme = \"hijack\"\n").unwrap();
        let err = Config::load_from_dir(&user_root).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::PackageScalarOverride { field: "theme", .. }
        ));
        assert!(err.to_string().contains("01-bad.toml"));
    }

    #[cfg(unix)]
    #[test]
    fn load_package_roots_reports_broken_and_cyclic_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let user_root = dir.path().join("user");
        fs::create_dir_all(&user_root).unwrap();

        let broken = dir.path().join("broken-pkg");
        std::os::unix::fs::symlink(dir.path().join("missing-target"), &broken).unwrap();
        fs::write(
            user_root.join("config.toml"),
            format!("package_roots = [\"{}\"]\n", broken.display()),
        )
        .unwrap();
        let err = Config::load_from_dir(&user_root).unwrap_err();
        assert!(matches!(err, ConfigError::ReadDir { .. }));
        assert!(err.to_string().contains(&broken.display().to_string()));

        let loop_a = dir.path().join("loop-a");
        let loop_b = dir.path().join("loop-b");
        std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
        std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();
        fs::write(
            user_root.join("config.toml"),
            format!("package_roots = [\"{}\"]\n", loop_a.display()),
        )
        .unwrap();
        let err = Config::load_from_dir(&user_root).unwrap_err();
        assert!(matches!(err, ConfigError::ReadDir { .. }));
    }

    #[test]
    fn tui_config_patch_merge_and_resolve_layer_all_fields() {
        let base_toml = indoc! {r#"
            [layout]
            slots = ["header", "transcript", "input", "statusline"]
            padding_x = 2

            [input]
            border = "rounded"
            prompt = "» "
            placeholder = "Ask..."
            padding_x = 2
            min_height = 2
            max_height = 8

            [chrome]
            transcript_border = true
            message_style = "prompt"
            tool_style = "card"
            density = "relaxed"
            show_dividers = true
        "#};
        let overlay_toml = indoc! {r#"
            [layout]
            slots = ["statusline", "transcript", "input", "hints"]
            padding_x = 3

            [input]
            border = "plain"
            prompt = "> "
            placeholder = "Type..."
            padding_x = 0
            min_height = 1
            max_height = 4

            [chrome]
            transcript_border = false
            message_style = "box"
            tool_style = "compact"
            density = "compact"
            show_dividers = false
        "#};

        let mut base: TuiConfigPatch = toml::from_str(base_toml).unwrap();
        let overlay: TuiConfigPatch = toml::from_str(overlay_toml).unwrap();

        base.merge(overlay);
        let resolved = base.resolve();

        assert_eq!(
            resolved.layout.slots,
            vec![
                LayoutSlot::Statusline,
                LayoutSlot::Transcript,
                LayoutSlot::Input,
                LayoutSlot::Hints,
            ]
        );
        assert_eq!(resolved.layout.padding_x, 3);
        assert_eq!(resolved.input.border, InputBorderStyle::Plain);
        assert_eq!(resolved.input.prompt, "> ");
        assert_eq!(resolved.input.placeholder, "Type...");
        assert_eq!(resolved.input.padding_x, 0);
        assert_eq!(resolved.input.min_height, 1);
        assert_eq!(resolved.input.max_height, 4);
        assert!(!resolved.chrome.transcript_border);
        assert_eq!(resolved.chrome.message_style, MessageStyle::Box);
        assert_eq!(resolved.chrome.tool_style, ToolStyle::Compact);
        assert_eq!(resolved.chrome.density, Density::Compact);
        assert!(!resolved.chrome.show_dividers);
    }

    #[test]
    fn tui_glyph_presets_and_patch_merge_layer_overrides() {
        let cases = [
            (
                "unicode",
                GlyphPreset::Unicode,
                "▎ ",
                "▸",
                "▾",
                "✓",
                "✗",
                "⋯",
                " · ",
            ),
            (
                "ascii",
                GlyphPreset::Ascii,
                "| ",
                ">",
                "v",
                "+",
                "x",
                "...",
                " | ",
            ),
            (
                "nerd",
                GlyphPreset::Nerd,
                "▎ ",
                "\u{f054}",
                "\u{f078}",
                "\u{f00c}",
                "\u{f00d}",
                "\u{f110}",
                " \u{e0b1} ",
            ),
        ];

        for (name, preset, bar, collapsed, expanded, ok, err, running, sep) in cases {
            let glyphs = TuiGlyphsConfig::from_preset(preset);
            assert_eq!(glyphs.preset, preset, "{name}");
            assert_eq!(glyphs.accent_bar, bar, "{name}");
            assert_eq!(glyphs.tool_collapsed, collapsed, "{name}");
            assert_eq!(glyphs.tool_expanded, expanded, "{name}");
            assert_eq!(glyphs.tool_ok, ok, "{name}");
            assert_eq!(glyphs.tool_error, err, "{name}");
            assert_eq!(glyphs.tool_running, running, "{name}");
            assert_eq!(glyphs.status_separator, sep, "{name}");
        }

        let base_toml = indoc! {r#"
            [glyphs]
            preset = "ascii"
            accent_bar = "! "
            tool_collapsed = ">"
            tool_expanded = "v"
            tool_ok = "OK"
            tool_error = "ERR"
            tool_running = "..."
            status_separator = " / "
        "#};
        let overlay_toml = indoc! {r#"
            [glyphs]
            preset = "nerd"
            accent_bar = "┃ "
            tool_collapsed = "+"
            tool_expanded = "-"
            tool_ok = "Y"
            tool_error = "N"
            tool_running = "*"
            status_separator = " :: "
        "#};

        let mut base: TuiConfigPatch = toml::from_str(base_toml).unwrap();
        let overlay: TuiConfigPatch = toml::from_str(overlay_toml).unwrap();

        base.merge(overlay);
        let resolved = base.resolve();

        assert_eq!(resolved.glyphs.preset, GlyphPreset::Nerd);
        assert_eq!(resolved.glyphs.accent_bar, "┃ ");
        assert_eq!(resolved.glyphs.tool_collapsed, "+");
        assert_eq!(resolved.glyphs.tool_expanded, "-");
        assert_eq!(resolved.glyphs.tool_ok, "Y");
        assert_eq!(resolved.glyphs.tool_error, "N");
        assert_eq!(resolved.glyphs.tool_running, "*");
        assert_eq!(resolved.glyphs.status_separator, " :: ");
    }
}
