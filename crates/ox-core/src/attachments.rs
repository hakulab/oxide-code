//! Multimodal attachment loading, MIME inference, and resolution across models and plugins.

use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use thiserror::Error;

use crate::catalog::CatalogModel;
use crate::config::{AttachmentPolicy, AttachmentsConfig};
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

fn format_too_large(path: Option<&Path>, size_bytes: u64, max_bytes: usize) -> String {
    match path {
        Some(path) => format!(
            "attachment `{}` ({size_bytes} bytes) exceeds max size ({max_bytes} bytes)",
            path.display()
        ),
        None => format!("attachment ({size_bytes} bytes) exceeds max size ({max_bytes} bytes)"),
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

/// Loads a regular file into a base64 [`ContentBlock::Attachment`], validating type and size first.
///
/// Opens the file once (following symlinks), checks `metadata.is_file()` and `len() <= max_bytes`,
/// and caps the read at `max_bytes + 1` bytes so a growing file cannot cause an unbounded read.
pub fn load_attachment_from_path(
    path: &Path,
    max_bytes: usize,
) -> Result<ContentBlock, AttachmentLoadError> {
    let file = File::open(path).map_err(|source| AttachmentLoadError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let metadata = file.metadata().map_err(|source| AttachmentLoadError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !metadata.is_file() {
        return Err(AttachmentLoadError::NotAFile {
            path: path.to_path_buf(),
        });
    }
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

fn strip_mime_params(raw: &str) -> &str {
    raw.split(';').next().unwrap_or("").trim()
}

fn is_text_media_type(media_type: &str) -> bool {
    media_type_matches("text/*", media_type)
}

fn decoded_base64_len(data: &str) -> usize {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let padding = trimmed.bytes().rev().take(2).filter(|&b| b == b'=').count();
    let payload_len = trimmed.len().saturating_sub(padding);
    (payload_len / 4) * 3
        + match payload_len % 4 {
            2 => 1,
            3 => 2,
            _ => 0,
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

    /// Attaches a [`PluginManager`] used to look up and invoke `attachment/convert` plugins.
    #[must_use]
    pub fn with_plugins(mut self, plugins: Arc<PluginManager>) -> Self {
        self.plugins = Some(plugins);
        self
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
        let within_limit = size_bytes <= max_bytes;
        let native_supported = self.model.supports_media_type(media_type);

        match self.config.policy {
            AttachmentPolicy::Error => {
                if !is_text_media_type(media_type) {
                    return Err(AttachmentError::Rejected {
                        media_type: media_type.clone(),
                    });
                }
                if !within_limit {
                    return Err(AttachmentError::TooLarge {
                        media_type: media_type.clone(),
                        size_bytes,
                        max_bytes,
                    });
                }
                Ok(vec![block.clone()])
            }

            AttachmentPolicy::NativeOnly => {
                if !native_supported {
                    return Err(AttachmentError::Unsupported {
                        media_type: media_type.clone(),
                        model: self.model.id.clone(),
                    });
                }
                if !within_limit {
                    return Err(AttachmentError::TooLarge {
                        media_type: media_type.clone(),
                        size_bytes,
                        max_bytes,
                    });
                }
                Ok(vec![block.clone()])
            }

            AttachmentPolicy::Auto => {
                if native_supported && within_limit {
                    return Ok(vec![block.clone()]);
                }
                if let Some(converted) = self
                    .try_convert_with_plugin(media_type, filename.as_deref(), source)
                    .await?
                {
                    return Ok(converted);
                }
                if !native_supported {
                    return Err(AttachmentError::Unsupported {
                        media_type: media_type.clone(),
                        model: self.model.id.clone(),
                    });
                }
                Err(AttachmentError::TooLarge {
                    media_type: media_type.clone(),
                    size_bytes,
                    max_bytes,
                })
            }

            AttachmentPolicy::PluginFirst => {
                if let Some(converted) = self
                    .try_convert_with_plugin(media_type, filename.as_deref(), source)
                    .await?
                {
                    return Ok(converted);
                }
                if !native_supported {
                    return Err(AttachmentError::Unsupported {
                        media_type: media_type.clone(),
                        model: self.model.id.clone(),
                    });
                }
                if !within_limit {
                    return Err(AttachmentError::TooLarge {
                        media_type: media_type.clone(),
                        size_bytes,
                        max_bytes,
                    });
                }
                Ok(vec![block.clone()])
            }
        }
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
        for block in &blocks {
            if let ContentBlock::Attachment {
                media_type: out_media_type,
                source: out_source,
                ..
            } = block
            {
                if !self.model.supports_media_type(out_media_type) {
                    return Err(AttachmentError::Unsupported {
                        media_type: out_media_type.clone(),
                        model: self.model.id.clone(),
                    });
                }
                let out_size = attachment_size_bytes(out_source);
                if out_size > max_bytes {
                    return Err(AttachmentError::TooLarge {
                        media_type: out_media_type.clone(),
                        size_bytes: out_size,
                        max_bytes,
                    });
                }
            }
        }

        Ok(Some(blocks))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use crate::catalog::InputModality;
    use crate::config::ProviderWire;
    use crate::message::Role;
    use crate::plugin::{PluginManifest, RpcError};
    use crate::test_support::{ScriptedPlugin, ScriptedReply};

    use super::*;

    fn test_model(
        modalities: Vec<InputModality>,
        max_attachment_bytes: Option<u64>,
    ) -> CatalogModel {
        CatalogModel {
            id: "test-model".into(),
            name: None,
            wire: ProviderWire::OpenAi,
            context_window: 128_000,
            max_output_tokens: 4_096,
            supports_reasoning: false,
            supported_efforts: Vec::new(),
            input_modalities: modalities,
            max_attachment_bytes,
        }
    }

    fn base64_attachment(media_type: &str, data: &str) -> ContentBlock {
        ContentBlock::Attachment {
            media_type: media_type.into(),
            filename: Some("sample.bin".into()),
            source: AttachmentSource::Base64 { data: data.into() },
        }
    }

    async fn converter_plugin(
        name: &str,
        patterns: Vec<&str>,
        reply_text: &str,
    ) -> Arc<crate::plugin::PluginClient> {
        let reply = reply_text.to_owned();
        let manifest = PluginManifest {
            name: name.into(),
            version: "0.1.0".into(),
            tools: Vec::new(),
            commands: Vec::new(),
            hooks: Vec::new(),
            prompt_sections: Vec::new(),
            attachment_converters: patterns.into_iter().map(str::to_owned).collect(),
            hints: Vec::new(),
            compaction: false,
        };
        Arc::new(
            ScriptedPlugin::new(manifest)
                .on_request("attachment/convert", move |_| {
                    ScriptedReply::Result(json!({
                        "blocks": [{ "type": "text", "text": reply }],
                    }))
                })
                .connect()
                .await
                .unwrap(),
        )
    }

    #[test]
    fn media_type_matching_handles_exact_wildcards_and_params() {
        assert!(media_type_matches("image/png", "IMAGE/PNG; charset=binary"));
        assert!(media_type_matches("video/*", "video/mp4"));
        assert!(media_type_matches("*/*", "application/pdf"));
        assert!(media_type_matches("*", "audio/mpeg"));
        assert!(!media_type_matches("image/*", "video/mp4"));
        assert!(!media_type_matches("", "image/png"));
        assert!(!media_type_matches("invalid", "image/png"));
    }

    #[tokio::test]
    async fn auto_policy_passes_through_native_and_converts_unsupported_or_oversized() {
        let model = test_model(vec![InputModality::Text, InputModality::Image], None);
        let plugin = converter_plugin(
            "doc-converter",
            vec!["application/pdf", "image/*"],
            "converted text",
        )
        .await;
        let plugins = Arc::new(PluginManager::from_clients(vec![plugin]));
        let cfg = AttachmentsConfig {
            policy: AttachmentPolicy::Auto,
            max_bytes: 8,
            converters: BTreeMap::new(),
        };
        let resolver = AttachmentResolver::new(cfg, model).with_plugins(plugins);

        // Supported and within max_bytes -> passes through unchanged.
        let small_img = base64_attachment("image/png", "aGVsbG8="); // 5 bytes
        let out = resolver.resolve_block(&small_img).await.unwrap();
        assert_eq!(out, vec![small_img]);

        // Unsupported media type -> routed to converter plugin.
        let pdf = base64_attachment("application/pdf", "aGVsbG8=");
        let out = resolver.resolve_block(&pdf).await.unwrap();
        assert_eq!(
            out,
            vec![ContentBlock::Text {
                text: "converted text".into(),
            }]
        );

        // Oversized native attachment -> routed to converter plugin.
        let big_img = base64_attachment("image/png", "aGVsbG8gd29ybGQh"); // 12 bytes > 8
        let out = resolver.resolve_block(&big_img).await.unwrap();
        assert_eq!(
            out,
            vec![ContentBlock::Text {
                text: "converted text".into(),
            }]
        );
    }

    #[tokio::test]
    async fn auto_policy_errors_when_no_converter_available() {
        let model = test_model(vec![InputModality::Text, InputModality::Image], Some(4));
        let resolver = AttachmentResolver::new(AttachmentsConfig::default(), model);

        let pdf = base64_attachment("application/pdf", "aGVsbG8=");
        assert!(matches!(
            resolver.resolve_block(&pdf).await,
            Err(AttachmentError::Unsupported { .. })
        ));

        let big_img = base64_attachment("image/png", "aGVsbG8="); // 5 bytes > model max 4
        assert!(matches!(
            resolver.resolve_block(&big_img).await,
            Err(AttachmentError::TooLarge {
                size_bytes: 5,
                max_bytes: 4,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn native_only_policy_never_invokes_plugins() {
        let model = test_model(vec![InputModality::Text, InputModality::Image], None);
        let plugin = converter_plugin("pdf-converter", vec!["application/pdf"], "converted").await;
        let plugins = Arc::new(PluginManager::from_clients(vec![plugin]));
        let cfg = AttachmentsConfig {
            policy: AttachmentPolicy::NativeOnly,
            max_bytes: 6,
            converters: BTreeMap::new(),
        };
        let resolver = AttachmentResolver::new(cfg, model).with_plugins(plugins);

        let small_img = base64_attachment("image/png", "aGVsbG8=");
        assert_eq!(
            resolver.resolve_block(&small_img).await.unwrap(),
            vec![small_img]
        );

        let pdf = base64_attachment("application/pdf", "aGVsbG8=");
        assert!(matches!(
            resolver.resolve_block(&pdf).await,
            Err(AttachmentError::Unsupported { .. })
        ));

        let big_img = base64_attachment("image/png", "aGVsbG8gd29ybGQh");
        assert!(matches!(
            resolver.resolve_block(&big_img).await,
            Err(AttachmentError::TooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn plugin_first_policy_prefers_converter_and_falls_back_to_native() {
        let model = test_model(vec![InputModality::Text, InputModality::Image], None);
        let img_plugin = converter_plugin("img-ocr", vec!["image/png"], "ocr text").await;
        let plugins = Arc::new(PluginManager::from_clients(vec![img_plugin]));
        let cfg = AttachmentsConfig {
            policy: AttachmentPolicy::PluginFirst,
            max_bytes: 64,
            converters: BTreeMap::new(),
        };
        let resolver = AttachmentResolver::new(cfg, model).with_plugins(plugins);

        // Matching plugin runs first even though model supports image/png natively.
        let png = base64_attachment("image/png", "aGVsbG8=");
        let out = resolver.resolve_block(&png).await.unwrap();
        assert_eq!(
            out,
            vec![ContentBlock::Text {
                text: "ocr text".into(),
            }]
        );

        // No plugin matches image/jpeg -> falls back to native pass-through.
        let jpeg = base64_attachment("image/jpeg", "aGVsbG8=");
        let out = resolver.resolve_block(&jpeg).await.unwrap();
        assert_eq!(out, vec![jpeg]);
    }

    #[tokio::test]
    async fn error_policy_rejects_non_text_and_allows_text_within_limit() {
        let model = test_model(vec![InputModality::Text, InputModality::Image], None);
        let cfg = AttachmentsConfig {
            policy: AttachmentPolicy::Error,
            max_bytes: 6,
            converters: BTreeMap::new(),
        };
        let resolver = AttachmentResolver::new(cfg, model);

        let img = base64_attachment("image/png", "aGVsbG8=");
        assert!(matches!(
            resolver.resolve_block(&img).await,
            Err(AttachmentError::Rejected { .. })
        ));

        let txt = base64_attachment("text/plain", "aGVsbG8=");
        assert_eq!(resolver.resolve_block(&txt).await.unwrap(), vec![txt]);

        let big_txt = base64_attachment("text/plain", "aGVsbG8gd29ybGQh");
        assert!(matches!(
            resolver.resolve_block(&big_txt).await,
            Err(AttachmentError::TooLarge { .. })
        ));
    }

    #[tokio::test]
    async fn converter_override_selects_configured_plugin_and_propagates_errors() {
        let model = test_model(vec![InputModality::Text], None);
        let default_converter =
            converter_plugin("default-converter", vec!["application/pdf"], "default").await;
        let custom_converter = converter_plugin("custom-converter", vec![], "custom").await;
        let failing_manifest = PluginManifest {
            name: "broken-converter".into(),
            version: "0.1.0".into(),
            tools: Vec::new(),
            commands: Vec::new(),
            hooks: Vec::new(),
            prompt_sections: Vec::new(),
            attachment_converters: vec!["video/*".into()],
            hints: Vec::new(),
            compaction: false,
        };
        let failing_converter = Arc::new(
            ScriptedPlugin::new(failing_manifest)
                .on_request("attachment/convert", |_| {
                    ScriptedReply::Error(RpcError::new(-32000, "ffmpeg failed"))
                })
                .connect()
                .await
                .unwrap(),
        );

        let plugins = Arc::new(PluginManager::from_clients(vec![
            default_converter,
            custom_converter,
            failing_converter,
        ]));
        let mut converters = BTreeMap::new();
        converters.insert("application/pdf".into(), "custom-converter".into());

        let cfg = AttachmentsConfig {
            policy: AttachmentPolicy::Auto,
            max_bytes: 1024,
            converters,
        };
        let resolver = AttachmentResolver::new(cfg, model).with_plugins(plugins);

        let msg = Message {
            role: Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "summarize".into(),
                },
                base64_attachment("application/pdf", "aGVsbG8="),
            ],
        };
        let messages = resolver.resolve_messages(&[msg]).await.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].content,
            vec![
                ContentBlock::Text {
                    text: "summarize".into(),
                },
                ContentBlock::Text {
                    text: "custom".into(),
                },
            ]
        );

        let video = base64_attachment("video/mp4", "aGVsbG8=");
        assert!(matches!(
            resolver.resolve_block(&video).await,
            Err(AttachmentError::PluginConvert { ref plugin, .. }) if plugin == "broken-converter"
        ));
    }

    #[test]
    fn decoded_base64_len_handles_short_padded_and_no_padding_inputs() {
        assert_eq!(decoded_base64_len(""), 0);
        assert_eq!(decoded_base64_len("="), 0);
        assert_eq!(decoded_base64_len("=="), 0);
        assert_eq!(decoded_base64_len("aGVsbG8="), 5);
        assert_eq!(decoded_base64_len("aGVsbG8"), 5);
        assert_eq!(decoded_base64_len("YQ=="), 1);
        assert_eq!(decoded_base64_len("YWI="), 2);
    }

    #[tokio::test]
    async fn wildcard_override_prefers_type_wildcard_over_catchall() {
        let model = test_model(vec![InputModality::Text], None);
        let catchall = converter_plugin("catchall-converter", vec![], "catchall").await;
        let video_only = converter_plugin("video-converter", vec![], "video").await;
        let plugins = Arc::new(PluginManager::from_clients(vec![catchall, video_only]));

        let mut converters = BTreeMap::new();
        converters.insert("*/*".into(), "catchall-converter".into());
        converters.insert("video/*".into(), "video-converter".into());

        let cfg = AttachmentsConfig {
            policy: AttachmentPolicy::Auto,
            max_bytes: 1024,
            converters,
        };
        let resolver = AttachmentResolver::new(cfg, model).with_plugins(plugins);

        let video = base64_attachment("video/mp4", "aGVsbG8=");
        assert_eq!(
            resolver.resolve_block(&video).await.unwrap(),
            vec![ContentBlock::Text {
                text: "video".into(),
            }]
        );

        let audio = base64_attachment("audio/mpeg", "aGVsbG8=");
        assert_eq!(
            resolver.resolve_block(&audio).await.unwrap(),
            vec![ContentBlock::Text {
                text: "catchall".into(),
            }]
        );
    }

    #[tokio::test]
    async fn blob_ref_passes_through_natively_and_errors_when_conversion_needed() {
        let model = test_model(vec![InputModality::Text, InputModality::Image], None);
        let plugin = converter_plugin("pdf-converter", vec!["application/pdf"], "text").await;
        let plugins = Arc::new(PluginManager::from_clients(vec![plugin]));
        let resolver =
            AttachmentResolver::new(AttachmentsConfig::default(), model).with_plugins(plugins);

        let img_blob = ContentBlock::Attachment {
            media_type: "image/png".into(),
            filename: None,
            source: AttachmentSource::BlobRef {
                sha256: "abc123".into(),
                size_bytes: 128,
            },
        };
        assert_eq!(
            resolver.resolve_block(&img_blob).await.unwrap(),
            vec![img_blob]
        );

        let pdf_blob = ContentBlock::Attachment {
            media_type: "application/pdf".into(),
            filename: None,
            source: AttachmentSource::BlobRef {
                sha256: "def456".into(),
                size_bytes: 128,
            },
        };
        assert!(matches!(
            resolver.resolve_block(&pdf_blob).await,
            Err(AttachmentError::BlobRefUnresolved { ref sha256 }) if sha256 == "def456"
        ));
    }

    #[tokio::test]
    async fn converter_output_rejects_empty_and_invalid_attachment_blocks() {
        let model = test_model(vec![InputModality::Text, InputModality::Image], Some(6));
        let empty_plugin = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                name: "empty-converter".into(),
                version: "0.1.0".into(),
                tools: Vec::new(),
                commands: Vec::new(),
                hooks: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_converters: vec!["application/pdf".into()],
                hints: Vec::new(),
                compaction: false,
            })
            .on_request("attachment/convert", |_| {
                ScriptedReply::Result(json!({ "blocks": [] }))
            })
            .connect()
            .await
            .unwrap(),
        );
        let unsupported_out = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                name: "bad-mime-converter".into(),
                version: "0.1.0".into(),
                tools: Vec::new(),
                commands: Vec::new(),
                hooks: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_converters: vec!["video/*".into()],
                hints: Vec::new(),
                compaction: false,
            })
            .on_request("attachment/convert", |_| {
                ScriptedReply::Result(json!({
                    "blocks": [{
                        "type": "attachment",
                        "media_type": "audio/mpeg",
                        "source": { "kind": "base64", "data": "aGVsbG8=" }
                    }]
                }))
            })
            .connect()
            .await
            .unwrap(),
        );
        let oversized_out = Arc::new(
            ScriptedPlugin::new(PluginManifest {
                name: "big-out-converter".into(),
                version: "0.1.0".into(),
                tools: Vec::new(),
                commands: Vec::new(),
                hooks: Vec::new(),
                prompt_sections: Vec::new(),
                attachment_converters: vec!["audio/*".into()],
                hints: Vec::new(),
                compaction: false,
            })
            .on_request("attachment/convert", |_| {
                ScriptedReply::Result(json!({
                    "blocks": [{
                        "type": "attachment",
                        "media_type": "image/png",
                        "source": { "kind": "base64", "data": "aGVsbG8gd29ybGQh" }
                    }]
                }))
            })
            .connect()
            .await
            .unwrap(),
        );

        let plugins = Arc::new(PluginManager::from_clients(vec![
            empty_plugin,
            unsupported_out,
            oversized_out,
        ]));
        let resolver =
            AttachmentResolver::new(AttachmentsConfig::default(), model).with_plugins(plugins);

        let pdf = base64_attachment("application/pdf", "aGVsbG8=");
        assert!(matches!(
            resolver.resolve_block(&pdf).await,
            Err(AttachmentError::EmptyConversion { ref plugin, .. }) if plugin == "empty-converter"
        ));

        let video = base64_attachment("video/mp4", "aGVsbG8=");
        assert!(matches!(
            resolver.resolve_block(&video).await,
            Err(AttachmentError::Unsupported { ref media_type, .. }) if media_type == "audio/mpeg"
        ));

        let audio = base64_attachment("audio/wav", "aGVsbG8=");
        assert!(matches!(
            resolver.resolve_block(&audio).await,
            Err(AttachmentError::TooLarge {
                size_bytes: 12,
                max_bytes: 6,
                ..
            })
        ));
    }

    #[test]
    fn infer_media_type_sniffs_magic_bytes_before_extension() {
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
        assert_eq!(
            infer_media_type(Some(Path::new("misnamed.txt")), &png),
            "image/png"
        );
        assert_eq!(
            infer_media_type(None, &[0xFF, 0xD8, 0xFF, 0xE0]),
            "image/jpeg"
        );
        assert_eq!(infer_media_type(None, b"GIF89a..."), "image/gif");
        assert_eq!(
            infer_media_type(None, b"RIFF\x00\x00\x00\x00WEBP"),
            "image/webp"
        );
        assert_eq!(infer_media_type(None, b"%PDF-1.7\n"), "application/pdf");
        assert_eq!(
            infer_media_type(None, b"RIFF\x00\x00\x00\x00WAVE"),
            "audio/wav"
        );
        assert_eq!(infer_media_type(None, b"ID3\x03\x00"), "audio/mpeg");
        assert_eq!(
            infer_media_type(None, &[0xFF, 0xFB, 0x90, 0x00]),
            "audio/mpeg"
        );
        let ftyp = |brand: &[u8; 4]| {
            let mut buf = [0, 0, 0, 0x18, b'f', b't', b'y', b'p', 0, 0, 0, 0];
            buf[8..12].copy_from_slice(brand);
            buf
        };
        assert_eq!(infer_media_type(None, &ftyp(b"isom")), "video/mp4");
        assert_eq!(infer_media_type(None, &ftyp(b"M4A ")), "audio/mp4");
        assert_eq!(infer_media_type(None, &ftyp(b"qt  ")), "video/quicktime");
        assert_eq!(
            infer_media_type(Some(Path::new("clip.bin")), &ftyp(b"\x80\x81\x82\x83")),
            "application/octet-stream"
        );
    }

    #[test]
    fn infer_media_type_falls_back_to_extension_and_utf8_heuristic() {
        assert_eq!(
            infer_media_type(Some(Path::new("diagram.SVG")), b"<svg/>"),
            "image/svg+xml"
        );
        assert_eq!(
            infer_media_type(Some(Path::new("notes.md")), b"# title"),
            "text/markdown"
        );
        assert_eq!(
            infer_media_type(Some(Path::new("data.unknown")), b"plain utf-8 text"),
            "text/plain"
        );
        assert_eq!(
            infer_media_type(Some(Path::new("blob.unknown")), &[0xFF, 0xFE, 0x00, 0x80]),
            "application/octet-stream"
        );
        assert_eq!(
            infer_media_type(None, &[0x80, 0x81]),
            "application/octet-stream"
        );
    }

    #[test]
    fn load_attachment_from_path_loads_file_and_rejects_oversized_or_directory() {
        let dir = tempfile::TempDir::new().expect("create temp dir");
        let file = dir.path().join("hello.png");
        let png_bytes = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x01];
        std::fs::write(&file, png_bytes).expect("write png");

        let block = load_attachment_from_path(&file, 64).expect("load valid file");
        assert_eq!(
            block,
            ContentBlock::Attachment {
                media_type: "image/png".into(),
                filename: Some("hello.png".into()),
                source: AttachmentSource::Base64 {
                    data: BASE64_STANDARD.encode(png_bytes),
                },
            }
        );

        assert!(matches!(
            load_attachment_from_path(&file, 4),
            Err(AttachmentLoadError::TooLarge {
                path: Some(ref p),
                size_bytes: 9,
                max_bytes: 4,
            }) if p == &file
        ));

        assert!(matches!(
            load_attachment_from_path(dir.path(), 64),
            Err(AttachmentLoadError::NotAFile { ref path }) if path == dir.path()
        ));

        let missing = dir.path().join("missing.bin");
        assert!(matches!(
            load_attachment_from_path(&missing, 64),
            Err(AttachmentLoadError::Io { ref path, .. }) if path == &missing
        ));
    }

    #[cfg(unix)]
    #[test]
    fn load_attachment_from_path_follows_symlink_to_file() {
        let dir = tempfile::TempDir::new().expect("create temp dir");
        let target = dir.path().join("target.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&target, b"hello via symlink").expect("write target");
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");

        let block = load_attachment_from_path(&link, 64).expect("load symlinked file");
        assert_eq!(
            block,
            ContentBlock::Attachment {
                media_type: "text/plain".into(),
                filename: Some("link.txt".into()),
                source: AttachmentSource::Base64 {
                    data: BASE64_STANDARD.encode(b"hello via symlink"),
                },
            }
        );
    }

    #[test]
    fn attachment_from_bytes_enforces_max_bytes() {
        let block = attachment_from_bytes(b"hello", "text/plain", Some("a.txt".into()), 5)
            .expect("exact limit should succeed");
        assert_eq!(
            block,
            ContentBlock::Attachment {
                media_type: "text/plain".into(),
                filename: Some("a.txt".into()),
                source: AttachmentSource::Base64 {
                    data: "aGVsbG8=".into(),
                },
            }
        );

        assert!(matches!(
            attachment_from_bytes(b"hello!", "text/plain", None, 5),
            Err(AttachmentLoadError::TooLarge {
                path: None,
                size_bytes: 6,
                max_bytes: 5,
            })
        ));
    }
}
