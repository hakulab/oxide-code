//! Multimodal attachment resolution coordinating model capabilities and converter plugins.

use std::sync::Arc;

use thiserror::Error;

use crate::catalog::CatalogModel;
use crate::config::{AttachmentPolicy, AttachmentsConfig};
use crate::message::{AttachmentSource, ContentBlock, Message};
use crate::plugin::{AttachmentConvertParams, PluginError, PluginManager};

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
}
