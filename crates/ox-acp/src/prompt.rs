use std::path::PathBuf;

use serde::Deserialize;

use ox_core::attachments::load_attachment_from_path;
use ox_core::config::AttachmentsConfig;
use ox_core::message::{AttachmentSource, ContentBlock};

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum PromptInput {
    Text(String),
    Blocks(Vec<PromptBlock>),
}

impl PromptInput {
    pub(crate) fn into_content_blocks(self) -> Result<Vec<ContentBlock>, String> {
        match self {
            Self::Text(text) => Ok(vec![ContentBlock::Text { text }]),

            Self::Blocks(blocks) => blocks
                .into_iter()
                .map(PromptBlock::into_content_block)
                .collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum PromptBlock {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    Audio {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    Resource {
        resource: EmbeddedResource,
    },
    ResourceLink {
        uri: String,
        #[serde(rename = "mimeType")]
        mime_type: Option<String>,
        name: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EmbeddedResource {
    uri: String,
    mime_type: Option<String>,
    text: Option<String>,
    blob: Option<String>,
}

impl PromptBlock {
    fn into_content_block(self) -> Result<ContentBlock, String> {
        match self {
            Self::Text { text } => Ok(ContentBlock::Text { text }),

            Self::Image { data, mime_type } | Self::Audio { data, mime_type } => {
                Ok(ContentBlock::Attachment {
                    media_type: mime_type,
                    filename: None,
                    source: AttachmentSource::Base64 { data },
                })
            }

            Self::Resource { resource } => match (resource.text, resource.blob) {
                (Some(text), None) => Ok(ContentBlock::Text { text }),

                (None, Some(blob)) => Ok(ContentBlock::Attachment {
                    media_type: resource
                        .mime_type
                        .unwrap_or_else(|| "application/octet-stream".to_owned()),
                    filename: filename_from_uri(&resource.uri),
                    source: AttachmentSource::Base64 { data: blob },
                }),

                _ => {
                    Err("embedded resource must provide exactly one of `text` or `blob`".to_owned())
                }
            },

            Self::ResourceLink {
                uri,
                mime_type,
                name,
            } => {
                let path = parse_file_uri(&uri)?;
                let mut block =
                    load_attachment_from_path(&path, AttachmentsConfig::default().max_bytes)
                        .map_err(|err| err.to_string())?;
                if let ContentBlock::Attachment {
                    media_type,
                    filename,
                    ..
                } = &mut block
                {
                    if let Some(mt) = mime_type {
                        *media_type = mt;
                    }
                    if let Some(n) = name {
                        *filename = Some(n);
                    }
                }
                Ok(block)
            }
        }
    }
}

fn parse_file_uri(uri: &str) -> Result<PathBuf, String> {
    let Some(rest) = uri.strip_prefix("file://") else {
        return Err(format!(
            "unsupported resource_link URI `{uri}`: only file:// URIs are supported"
        ));
    };
    let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path_part.starts_with('/') {
        return Err(format!(
            "unsupported resource_link URI `{uri}`: only local file:// URIs are supported"
        ));
    }
    let decoded = percent_decode_uri(path_part)
        .ok_or_else(|| format!("invalid percent-encoding in URI `{uri}`"))?;
    if decoded.is_empty() {
        return Err(format!("empty file path in URI `{uri}`"));
    }
    Ok(PathBuf::from(decoded))
}

fn filename_from_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim_end_matches('/');
    let segment = trimmed.split('/').next_back()?;
    if segment.is_empty() {
        return None;
    }
    percent_decode_uri(segment).or_else(|| Some(segment.to_owned()))
}

fn percent_decode_uri(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let hi = hex_nibble(*bytes.get(idx + 1)?)?;
            let lo = hex_nibble(*bytes.get(idx + 2)?)?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
