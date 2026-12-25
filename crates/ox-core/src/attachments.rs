//! Multimodal attachment loading, MIME inference, and resolution across models and plugins.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use thiserror::Error;

use crate::catalog::{CatalogModel, InputModality};
use crate::config::{AttachmentPolicy, AttachmentsConfig, ProviderWire};
use crate::message::{AttachmentSource, ContentBlock, Message};
use crate::plugin::{AttachmentConvertParams, PluginError, PluginManager};

/// Errors produced while loading an attachment from disk or memory.
#[derive(Debug, Error)]
pub enum AttachmentLoadError {
    /// Filesystem I/O failed while inspecting or reading the attachment.
    #[error("failed to read attachment `{}`: {source}", path.display())]
    Io {
        /// Path that could not be inspected or read.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Target path is not a regular file (for example a directory or FIFO).
    #[error("attachment path `{}` is not a regular file", path.display())]
    NotAFile {
        /// Path that was not a regular file.
        path: PathBuf,
    },
    /// Attachment payload exceeds the configured maximum byte size.
    #[error("{}", format_too_large(path.as_deref(), *size_bytes, *max_bytes))]
    TooLarge {
        /// Source path when loaded from disk.
        path: Option<PathBuf>,
        /// Observed payload size in bytes.
        size_bytes: u64,
        /// Maximum allowed payload size in bytes.
        max_bytes: usize,
    },
}

/// Errors produced while resolving message attachments for a target model.
#[derive(Debug, Error)]
pub enum AttachmentError {
    /// Non-text attachment was rejected by [`AttachmentPolicy::Error`].
    #[error("attachment `{media_type}` rejected by attachment policy `error`")]
    Rejected {
        /// MIME media type of the rejected attachment.
        media_type: String,
    },
    /// Target model does not accept `media_type` and no converter plugin is available.
    #[error(
        "model `{model}` does not support attachment `{media_type}` and no converter plugin is available"
    )]
    Unsupported {
        /// MIME media type of the unsupported attachment.
        media_type: String,
        /// Target model identifier.
        model: String,
    },
    /// Attachment exceeds the configured or model maximum size and no converter plugin is
    /// available.
    #[error(
        "attachment `{media_type}` ({size_bytes} bytes) exceeds max size ({max_bytes} bytes) \
         and no converter plugin is available"
    )]
    TooLarge {
        /// MIME media type of the oversized attachment.
        media_type: String,
        /// Attachment payload size in bytes.
        size_bytes: usize,
        /// Effective maximum allowed payload size in bytes.
        max_bytes: usize,
    },
    /// Content-addressed blob reference cannot be sent to a converter plugin without bytes.
    #[error("blob reference `{sha256}` cannot be converted without resolving its payload bytes")]
    BlobRefUnresolved {
        /// Lowercase hex SHA-256 digest of the unresolved blob.
        sha256: String,
    },
    /// Converter plugin returned an empty block list.
    #[error("converter plugin `{plugin}` returned no blocks for `{media_type}`")]
    EmptyConversion {
        /// Name of the converter plugin.
        plugin: String,
        /// MIME media type of the attachment.
        media_type: String,
    },
    /// Converter plugin returned a disallowed content block kind (such as a tool call or reasoning
    /// block).
    #[error(
        "converter plugin `{plugin}` returned unsupported block kind `{kind}` for `{media_type}`"
    )]
    InvalidConvertedBlock {
        /// Name of the converter plugin.
        plugin: String,
        /// MIME media type of the attachment.
        media_type: String,
        /// Disallowed content block kind name.
        kind: &'static str,
    },
    /// Text attachment payload could not be decoded from base64 or UTF-8.
    #[error("failed to decode text attachment `{media_type}`: {reason}")]
    InvalidText {
        /// MIME media type of the attachment.
        media_type: String,
        /// Human-readable decode failure reason.
        reason: String,
    },
    /// Converter plugin failed while processing an attachment.
    #[error("converter plugin `{plugin}` failed for `{media_type}`: {source}")]
    PluginConvert {
        /// Name of the converter plugin.
        plugin: String,
        /// MIME media type of the attachment.
        media_type: String,
        /// Underlying plugin RPC error.
        source: PluginError,
    },
}

/// Resolves [`ContentBlock::Attachment`] blocks against model capabilities and converter plugins.
#[derive(Debug, Clone)]
pub struct AttachmentResolver {
    config: AttachmentsConfig,
    model: CatalogModel,
    plugins: Option<Arc<PluginManager>>,
}

impl AttachmentResolver {
    /// Creates an [`AttachmentResolver`] for `model` using `config` and no converter plugins.
    #[must_use]
    pub fn new(config: AttachmentsConfig, model: CatalogModel) -> Self {
        Self {
            config,
            model,
            plugins: None,
        }
    }

    /// Creates an [`AttachmentResolver`] for an optional [`CatalogModel`], falling back to a
    /// text-only placeholder model when `catalog_model` is `None` and [`AttachmentPolicy::Error`]
    /// is configured.
    #[must_use]
    pub fn from_optional_model(
        config: AttachmentsConfig,
        catalog_model: Option<CatalogModel>,
    ) -> Option<Self> {
        let model = match catalog_model {
            Some(model) => model,
            None if config.policy == AttachmentPolicy::Error => uncataloged_text_only_model(),
            None => return None,
        };
        Some(Self::new(config, model))
    }

    /// Attaches a [`PluginManager`] used to look up and invoke `attachment/convert` plugins.
    #[must_use]
    pub fn with_plugins(mut self, plugins: Arc<PluginManager>) -> Self {
        self.plugins = Some(plugins);
        self
    }

    /// Returns a clone of this resolver with its optional converter [`PluginManager`] replaced,
    /// preserving attachment config and target model.
    #[must_use]
    pub fn with_optional_plugins(&self, plugins: Option<Arc<PluginManager>>) -> Self {
        Self {
            config: self.config.clone(),
            model: self.model.clone(),
            plugins,
        }
    }

    /// Returns the [`AttachmentsConfig`] used by this resolver.
    #[must_use]
    pub const fn config(&self) -> &AttachmentsConfig {
        &self.config
    }

    pub(crate) fn plugins(&self) -> Option<&Arc<PluginManager>> {
        self.plugins.as_ref()
    }

    /// Returns the [`CatalogModel`] currently targeted by this resolver.
    #[must_use]
    pub const fn model(&self) -> &CatalogModel {
        &self.model
    }

    /// Returns a clone of this resolver targeting `model`, preserving attachment config and
    /// plugins.
    #[must_use]
    pub fn with_model(&self, model: CatalogModel) -> Self {
        Self {
            config: self.config.clone(),
            model,
            plugins: self.plugins.clone(),
        }
    }

    /// Returns a clone of this resolver targeting `catalog_model`, or a text-only fallback when
    /// `catalog_model` is `None` and [`AttachmentPolicy::Error`] is active.
    ///
    /// Returns `None` when `catalog_model` is `None` and the policy is not
    /// [`AttachmentPolicy::Error`].
    #[must_use]
    pub(crate) fn for_optional_model(&self, catalog_model: Option<&CatalogModel>) -> Option<Self> {
        Self::from_optional_model(self.config.clone(), catalog_model.cloned())
            .map(|resolver| resolver.with_optional_plugins(self.plugins.clone()))
    }

    /// Returns the effective maximum payload size in bytes, taking the stricter of
    /// [`AttachmentsConfig::max_bytes`] and [`CatalogModel::max_attachment_bytes`].
    #[must_use]
    pub fn effective_max_bytes(&self) -> usize {
        self.model
            .max_attachment_bytes
            .map_or(self.config.max_bytes, |model_max| {
                self.config
                    .max_bytes
                    .min(usize::try_from(model_max).unwrap_or(usize::MAX))
            })
    }

    /// Resolves all attachments across `messages`, preserving non-attachment blocks unchanged.
    pub async fn resolve_messages(
        &self,
        messages: &[Message],
    ) -> Result<Vec<Message>, AttachmentError> {
        let mut resolved = Vec::with_capacity(messages.len());
        for message in messages {
            resolved.push(self.resolve_message(message).await?);
        }
        Ok(resolved)
    }

    /// Resolves all attachments inside `message`, preserving non-attachment blocks unchanged.
    pub async fn resolve_message(&self, message: &Message) -> Result<Message, AttachmentError> {
        let mut content = Vec::with_capacity(message.content.len());
        for block in &message.content {
            content.extend(self.resolve_block(block).await?);
        }
        Ok(Message {
            role: message.role,
            content,
            loaded_skills: message.loaded_skills.clone(),
            compaction: message.compaction.clone(),
            display: message.display.clone(),
        })
    }

    /// Resolves a single [`ContentBlock`], returning one or more replacement blocks.
    pub async fn resolve_block(
        &self,
        block: &ContentBlock,
    ) -> Result<Vec<ContentBlock>, AttachmentError> {
        let ContentBlock::Attachment {
            media_type,
            filename,
            source,
        } = block
        else {
            return Ok(vec![block.clone()]);
        };

        let size_bytes = attachment_size_bytes(source);
        let max_bytes = self.effective_max_bytes();

        let try_plugin = match self.config.policy {
            AttachmentPolicy::Auto => {
                !(self.model.supports_media_type(media_type) && size_bytes <= max_bytes)
            }

            AttachmentPolicy::NativeOnly => false,

            AttachmentPolicy::PluginFirst => true,

            AttachmentPolicy::Error => {
                if !is_text_media_type(media_type) {
                    return Err(AttachmentError::Rejected {
                        media_type: media_type.clone(),
                    });
                }
                Self::ensure_within_limit(media_type, size_bytes, max_bytes)?;
                return decode_text_or_passthrough(block, media_type, source);
            }
        };

        if try_plugin
            && let Some(converted) = self
                .try_convert_with_plugin(media_type, filename.as_deref(), source)
                .await?
        {
            return Ok(converted);
        }

        self.ensure_supported(media_type)?;
        Self::ensure_within_limit(media_type, size_bytes, max_bytes)?;
        decode_text_or_passthrough(block, media_type, source)
    }

    async fn try_convert_with_plugin(
        &self,
        media_type: &str,
        filename: Option<&str>,
        source: &AttachmentSource,
    ) -> Result<Option<Vec<ContentBlock>>, AttachmentError> {
        let Some(plugins) = &self.plugins else {
            return Ok(None);
        };
        let Some(client) = plugins.find_attachment_converter(media_type, &self.config.converters)
        else {
            return Ok(None);
        };

        let data_base64 = match source {
            AttachmentSource::Base64 { data } => Some(data.clone()),
            AttachmentSource::BlobRef { sha256, .. } => {
                return Err(AttachmentError::BlobRefUnresolved {
                    sha256: sha256.clone(),
                });
            }
        };
        let params = AttachmentConvertParams {
            media_type: media_type.to_owned(),
            filename: filename.map(str::to_owned),
            path: None,
            data_base64,
            target_modalities: self.model.input_modalities.clone(),
        };

        let plugin_name = client.manifest().name.clone();
        let blocks = client.convert_attachment(&params).await.map_err(|source| {
            AttachmentError::PluginConvert {
                plugin: plugin_name.clone(),
                media_type: media_type.to_owned(),
                source,
            }
        })?;

        if blocks.is_empty() {
            return Err(AttachmentError::EmptyConversion {
                plugin: plugin_name,
                media_type: media_type.to_owned(),
            });
        }

        let max_bytes = self.effective_max_bytes();
        let mut resolved = Vec::with_capacity(blocks.len());
        for block in blocks {
            match block {
                ContentBlock::Text { .. } => resolved.push(block),

                ContentBlock::Attachment {
                    media_type: ref out_media_type,
                    source: ref out_source @ AttachmentSource::Base64 { .. },
                    ..
                } => {
                    self.ensure_supported(out_media_type)?;
                    let out_size = attachment_size_bytes(out_source);
                    Self::ensure_within_limit(out_media_type, out_size, max_bytes)?;
                    resolved.extend(decode_text_or_passthrough(
                        &block,
                        out_media_type,
                        out_source,
                    )?);
                }

                ContentBlock::Attachment {
                    source: AttachmentSource::BlobRef { sha256, .. },
                    ..
                } => {
                    return Err(AttachmentError::BlobRefUnresolved { sha256 });
                }

                other => {
                    return Err(AttachmentError::InvalidConvertedBlock {
                        plugin: plugin_name,
                        media_type: media_type.to_owned(),
                        kind: content_block_kind(&other),
                    });
                }
            }
        }

        Ok(Some(resolved))
    }

    fn ensure_supported(&self, media_type: &str) -> Result<(), AttachmentError> {
        if !self.model.supports_media_type(media_type) {
            return Err(AttachmentError::Unsupported {
                media_type: media_type.to_owned(),
                model: self.model.id.clone(),
            });
        }
        Ok(())
    }

    fn ensure_within_limit(
        media_type: &str,
        size_bytes: usize,
        max_bytes: usize,
    ) -> Result<(), AttachmentError> {
        if size_bytes > max_bytes {
            return Err(AttachmentError::TooLarge {
                media_type: media_type.to_owned(),
                size_bytes,
                max_bytes,
            });
        }
        Ok(())
    }
}

/// Infers a MIME media type using magic bytes first, then file extension, then a UTF-8 heuristic.
#[must_use]
pub fn infer_media_type(path: Option<&Path>, bytes: &[u8]) -> String {
    if let Some(sniffed) = sniff_magic_bytes(bytes) {
        return sniffed.to_owned();
    }
    if let Some(ext) = path.and_then(|p| p.extension()).and_then(|e| e.to_str())
        && let Some(from_ext) = media_type_from_extension(ext)
    {
        return from_ext.to_owned();
    }
    if std::str::from_utf8(bytes).is_ok() {
        return "text/plain".to_owned();
    }
    "application/octet-stream".to_owned()
}

/// Loads a regular file into a base64 [`ContentBlock::Attachment`], validating type and size first.
///
/// Opens the file once (following symlinks), checks `metadata.is_file()` and `len() <= max_bytes`,
/// and caps the read at `max_bytes + 1` bytes so a growing file cannot cause an unbounded read.
pub fn load_attachment_from_path(
    path: &Path,
    max_bytes: usize,
) -> Result<ContentBlock, AttachmentLoadError> {
    let Some(file) =
        ox_sys::fs::open_regular_nonblocking(path).map_err(|source| AttachmentLoadError::Io {
            path: path.to_path_buf(),
            source,
        })?
    else {
        return Err(AttachmentLoadError::NotAFile {
            path: path.to_path_buf(),
        });
    };
    let metadata = file.metadata().map_err(|source| AttachmentLoadError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let size_bytes = metadata.len();
    if size_bytes > max_bytes as u64 {
        return Err(AttachmentLoadError::TooLarge {
            path: Some(path.to_path_buf()),
            size_bytes,
            max_bytes,
        });
    }

    let mut bytes = Vec::with_capacity(usize::try_from(size_bytes).unwrap_or(0).min(max_bytes));
    let limit = (max_bytes as u64).saturating_add(1);
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|source| AttachmentLoadError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    if bytes.len() > max_bytes {
        return Err(AttachmentLoadError::TooLarge {
            path: Some(path.to_path_buf()),
            size_bytes: bytes.len() as u64,
            max_bytes,
        });
    }

    let media_type = infer_media_type(Some(path), &bytes);
    let filename = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    attachment_from_bytes(&bytes, media_type, filename, max_bytes)
}

/// Encodes raw bytes into a base64 [`ContentBlock::Attachment`] after checking `max_bytes`.
pub fn attachment_from_bytes(
    bytes: &[u8],
    media_type: impl Into<String>,
    filename: Option<String>,
    max_bytes: usize,
) -> Result<ContentBlock, AttachmentLoadError> {
    if bytes.len() > max_bytes {
        return Err(AttachmentLoadError::TooLarge {
            path: None,
            size_bytes: bytes.len() as u64,
            max_bytes,
        });
    }
    Ok(ContentBlock::Attachment {
        media_type: media_type.into(),
        filename,
        source: AttachmentSource::Base64 {
            data: BASE64_STANDARD.encode(bytes),
        },
    })
}

/// Returns `true` when `media_type` matches `pattern` (exact MIME match, `type/*`, `*/*`, or `*`).
///
/// MIME parameters (such as `; charset=utf-8`) are ignored and matching is ASCII case-insensitive.
#[must_use]
pub fn media_type_matches(pattern: &str, media_type: &str) -> bool {
    let pat = strip_mime_params(pattern);
    let mt = strip_mime_params(media_type);
    if pat.is_empty() || mt.is_empty() {
        return false;
    }
    if pat == "*" || pat == "*/*" {
        return true;
    }
    if let Some((pat_type, pat_sub)) = pat.split_once('/')
        && let Some((mt_type, mt_sub)) = mt.split_once('/')
    {
        if pat_sub == "*" {
            return pat_type.eq_ignore_ascii_case(mt_type);
        }
        return pat_type.eq_ignore_ascii_case(mt_type) && pat_sub.eq_ignore_ascii_case(mt_sub);
    }
    false
}

/// Returns the decoded byte length of a base64 string, ignoring ASCII whitespace and handling
/// inputs with or without `=` padding.
#[must_use]
pub fn decoded_base64_len(data: &str) -> usize {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let non_ws = trimmed.bytes().filter(|b| !b.is_ascii_whitespace()).count();
    let padding = trimmed
        .bytes()
        .rev()
        .filter(|b| !b.is_ascii_whitespace())
        .take_while(|&b| b == b'=')
        .count()
        .min(2);
    let full_quads = non_ws / 4;
    let tail_bytes = match non_ws % 4 {
        2 => 1,
        3 => 2,
        _ => 0,
    };
    (full_quads * 3 + tail_bytes).saturating_sub(padding)
}

pub(crate) fn strip_mime_params(raw: &str) -> &str {
    raw.split(';').next().unwrap_or("").trim()
}

pub(crate) fn is_text_media_type(media_type: &str) -> bool {
    media_type_matches("text/*", media_type)
        || media_type_matches("application/json", media_type)
        || media_type_matches("application/xml", media_type)
}

fn format_too_large(path: Option<&Path>, size_bytes: u64, max_bytes: usize) -> String {
    match path {
        Some(path) => format!(
            "attachment `{}` ({size_bytes} bytes) exceeds max size ({max_bytes} bytes)",
            path.display()
        ),
        None => format!("attachment ({size_bytes} bytes) exceeds max size ({max_bytes} bytes)"),
    }
}

fn uncataloged_text_only_model() -> CatalogModel {
    CatalogModel {
        id: String::new(),
        name: None,
        wire: ProviderWire::OpenAi,
        context_window: 0,
        max_output_tokens: 0,
        supports_reasoning: false,
        supported_efforts: Vec::new(),
        input_modalities: vec![InputModality::Text],
        max_attachment_bytes: None,
        pricing: None,
    }
}

fn attachment_size_bytes(source: &AttachmentSource) -> usize {
    match source {
        AttachmentSource::Base64 { data } => decoded_base64_len(data),
        AttachmentSource::BlobRef { size_bytes, .. } => {
            usize::try_from(*size_bytes).unwrap_or(usize::MAX)
        }
    }
}

/// Decodes `text/*`, `application/json`, and `application/xml` [`ContentBlock::Attachment`] blocks
/// across `messages` into [`ContentBlock::Text`] blocks, passing all other blocks through
/// unchanged.
pub fn decode_text_attachments_in_messages(
    messages: &[Message],
) -> Result<Vec<Message>, AttachmentError> {
    let mut resolved = Vec::with_capacity(messages.len());
    for message in messages {
        let mut content = Vec::with_capacity(message.content.len());
        for block in &message.content {
            match block {
                ContentBlock::Attachment {
                    media_type, source, ..
                } => content.extend(decode_text_or_passthrough(block, media_type, source)?),
                _ => content.push(block.clone()),
            }
        }
        resolved.push(Message {
            role: message.role,
            content,
            loaded_skills: message.loaded_skills.clone(),
            compaction: message.compaction.clone(),
            display: message.display.clone(),
        });
    }
    Ok(resolved)
}

fn decode_text_or_passthrough(
    block: &ContentBlock,
    media_type: &str,
    source: &AttachmentSource,
) -> Result<Vec<ContentBlock>, AttachmentError> {
    if !is_text_media_type(media_type) {
        return Ok(vec![block.clone()]);
    }
    let data = match source {
        AttachmentSource::Base64 { data } => data,
        AttachmentSource::BlobRef { sha256, .. } => {
            return Err(AttachmentError::BlobRefUnresolved {
                sha256: sha256.clone(),
            });
        }
    };
    let bytes =
        BASE64_STANDARD
            .decode(data.trim())
            .map_err(|err| AttachmentError::InvalidText {
                media_type: media_type.to_owned(),
                reason: err.to_string(),
            })?;
    let text = String::from_utf8(bytes).map_err(|err| AttachmentError::InvalidText {
        media_type: media_type.to_owned(),
        reason: err.to_string(),
    })?;
    Ok(vec![ContentBlock::Text { text }])
}

const fn content_block_kind(block: &ContentBlock) -> &'static str {
    match block {
        ContentBlock::Text { .. } => "text",
        ContentBlock::Attachment { .. } => "attachment",
        ContentBlock::Reasoning { .. } => "reasoning",
        ContentBlock::RedactedReasoning { .. } => "redacted_reasoning",
        ContentBlock::ToolCall { .. } => "tool_call",
        ContentBlock::ToolResult { .. } => "tool_result",
    }
}

fn sniff_magic_bytes(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"%PDF-") {
        return Some("application/pdf");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some("audio/wav");
    }
    if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && matches!(bytes[1], 0xFB | 0xF3 | 0xF2 | 0xFA))
    {
        return Some("audio/mpeg");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return match &bytes[8..12] {
            b"M4A " => Some("audio/mp4"),
            b"qt  " => Some("video/quicktime"),
            b"isom" | b"iso2" | b"mp41" | b"mp42" | b"M4V " => Some("video/mp4"),
            _ => None,
        };
    }
    None
}

fn media_type_from_extension(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "svg" => Some("image/svg+xml"),
        "pdf" => Some("application/pdf"),
        "wav" => Some("audio/wav"),
        "mp3" => Some("audio/mpeg"),
        "ogg" => Some("audio/ogg"),
        "flac" => Some("audio/flac"),
        "m4a" => Some("audio/mp4"),
        "mp4" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        "mov" => Some("video/quicktime"),
        "json" => Some("application/json"),
        "xml" => Some("application/xml"),
        "html" | "htm" => Some("text/html"),
        "css" => Some("text/css"),
        "csv" => Some("text/csv"),
        "md" | "markdown" => Some("text/markdown"),
        "txt" => Some("text/plain"),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
