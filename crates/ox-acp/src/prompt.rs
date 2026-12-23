//! ACP `session/prompt` content block decoding, attachment size validation, and `file://` URI
//! handling.

use std::path::PathBuf;

use ox_core::agent::SteeringMessage;
use ox_core::attachments::{decoded_base64_len, load_attachment_from_path};
use ox_core::message::{AttachmentSource, ContentBlock};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum PromptInput {
    Text(String),
    Blocks(Vec<PromptBlock>),
}

impl PromptInput {
    pub(crate) fn into_content_blocks(
        self,
        attachment_max_bytes: usize,
    ) -> Result<Vec<ContentBlock>, String> {
        match self {
            Self::Text(text) => Ok(vec![ContentBlock::Text { text }]),

            Self::Blocks(blocks) => blocks
                .into_iter()
                .map(|block| block.into_content_block(attachment_max_bytes))
                .collect(),
        }
    }

    pub(crate) fn into_steering_message(
        self,
        attachment_max_bytes: usize,
    ) -> Result<SteeringMessage, String> {
        let blocks = self.into_content_blocks(attachment_max_bytes)?;
        let message = SteeringMessage::blocks(blocks);
        if message.is_empty() {
            return Err("steering prompt must not be empty".to_owned());
        }
        Ok(message)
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
    fn into_content_block(self, attachment_max_bytes: usize) -> Result<ContentBlock, String> {
        match self {
            Self::Text { text } => Ok(ContentBlock::Text { text }),

            Self::Image { data, mime_type } | Self::Audio { data, mime_type } => {
                validate_inline_base64_size(&data, attachment_max_bytes)?;
                Ok(ContentBlock::Attachment {
                    media_type: mime_type,
                    filename: None,
                    source: AttachmentSource::Base64 { data },
                })
            }

            Self::Resource { resource } => match (resource.text, resource.blob) {
                (Some(text), None) => Ok(ContentBlock::Text { text }),

                (None, Some(blob)) => {
                    validate_inline_base64_size(&blob, attachment_max_bytes)?;
                    Ok(ContentBlock::Attachment {
                        media_type: resource
                            .mime_type
                            .unwrap_or_else(|| "application/octet-stream".to_owned()),
                        filename: filename_from_uri(&resource.uri),
                        source: AttachmentSource::Base64 { data: blob },
                    })
                }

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
                let mut block = load_attachment_from_path(&path, attachment_max_bytes)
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

fn validate_inline_base64_size(data: &str, max_bytes: usize) -> Result<(), String> {
    let decoded_bytes = decoded_base64_len(data);
    if decoded_bytes > max_bytes {
        return Err(format!(
            "attachment ({decoded_bytes} bytes) exceeds max size ({max_bytes} bytes)"
        ));
    }
    Ok(())
}

fn filename_from_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim_end_matches('/');
    let segment = trimmed.split('/').next_back()?;
    if segment.is_empty() {
        return None;
    }
    percent_decode_uri(segment).or_else(|| Some(segment.to_owned()))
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
    Ok(PathBuf::from(decoded))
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ox_core::message::{AttachmentSource, ContentBlock};
    use serde_json::json;
    use tempfile::TempDir;

    use super::{PromptBlock, PromptInput, filename_from_uri, parse_file_uri};

    #[test]
    fn inline_base64_blocks_enforce_attachment_max_bytes() {
        // "aGVsbG8=" decodes to 5 bytes ("hello").
        let cases = [
            (
                "image",
                json!({
                    "type": "image",
                    "data": "aGVsbG8=",
                    "mimeType": "image/png"
                }),
            ),
            (
                "audio",
                json!({
                    "type": "audio",
                    "data": "aGVsbG8=",
                    "mimeType": "audio/wav"
                }),
            ),
            (
                "resource.blob",
                json!({
                    "type": "resource",
                    "resource": {
                        "uri": "file:///tmp/payload.bin",
                        "blob": "aGVsbG8="
                    }
                }),
            ),
        ];

        for (label, payload) in cases {
            let exact: PromptBlock = serde_json::from_value(payload.clone()).expect("valid block");
            exact
                .into_content_block(5)
                .unwrap_or_else(|err| panic!("{label} at exact limit should succeed: {err}"));

            let oversized: PromptBlock = serde_json::from_value(payload).expect("valid block");
            let err = oversized
                .into_content_block(4)
                .expect_err("payload exceeding attachment_max_bytes must fail");
            assert!(
                err.contains("5 bytes") && err.contains("4 bytes"),
                "unexpected error for {label}: {err}"
            );
        }
    }

    #[test]
    fn embedded_resource_blob_defaults_mime_type_to_octet_stream_and_rejects_invalid_variants() {
        let fallback: PromptInput = serde_json::from_value(json!([
            {
                "type": "resource",
                "resource": {
                    "uri": "file:///tmp/my%20file.bin",
                    "blob": "aGVsbG8="
                }
            }
        ]))
        .expect("valid prompt input");

        let blocks = fallback.into_content_blocks(1024).expect("valid block");
        assert_eq!(
            blocks,
            vec![ContentBlock::Attachment {
                media_type: "application/octet-stream".to_owned(),
                filename: Some("my file.bin".to_owned()),
                source: AttachmentSource::Base64 {
                    data: "aGVsbG8=".to_owned(),
                },
            }]
        );

        let invalid_cases = [
            (
                "both text and blob",
                json!({
                    "type": "resource",
                    "resource": {
                        "uri": "file:///tmp/ambiguous.txt",
                        "text": "hello",
                        "blob": "aGVsbG8="
                    }
                }),
            ),
            (
                "neither text nor blob",
                json!({
                    "type": "resource",
                    "resource": {
                        "uri": "file:///tmp/empty.txt"
                    }
                }),
            ),
        ];

        for (name, payload) in invalid_cases {
            let block: PromptBlock = serde_json::from_value(payload).expect("valid prompt block");
            let err = block
                .into_content_block(1024)
                .expect_err("invalid embedded resource must fail");
            assert!(
                err.contains("exactly one of `text` or `blob`"),
                "unexpected error for {name}: {err}"
            );
        }
    }

    #[test]
    fn resource_link_applies_mime_type_and_name_overrides_and_surfaces_load_errors() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("chart.png");
        std::fs::write(&path, b"\x89PNG\r\n\x1a\nfake").expect("write png");

        let uri = format!("file://{}", path.display());
        let with_overrides: PromptBlock = serde_json::from_value(json!({
            "type": "resource_link",
            "uri": uri,
            "mimeType": "image/webp",
            "name": "renamed.webp"
        }))
        .expect("valid resource_link");

        let block = with_overrides
            .into_content_block(1024)
            .expect("resource_link loads");
        assert!(matches!(
            block,
            ContentBlock::Attachment {
                media_type,
                filename,
                source: AttachmentSource::Base64 { data },
            } if media_type == "image/webp"
                && filename.as_deref() == Some("renamed.webp")
                && !data.is_empty()
        ));

        let oversized: PromptBlock = serde_json::from_value(json!({
            "type": "resource_link",
            "uri": uri,
        }))
        .expect("valid resource_link");
        let size_err = oversized
            .into_content_block(4)
            .expect_err("attachment exceeding configured max_bytes must fail");
        assert!(
            size_err.contains("exceeds")
                || size_err.contains("too large")
                || size_err.contains('4'),
            "unexpected size error: {size_err}"
        );

        let missing_uri = format!("file://{}", dir.path().join("missing.png").display());
        let missing: PromptBlock = serde_json::from_value(json!({
            "type": "resource_link",
            "uri": missing_uri
        }))
        .expect("valid resource_link");

        let err = missing
            .into_content_block(1024)
            .expect_err("missing file must error");
        assert!(err.contains("missing.png"));
    }

    #[test]
    fn filename_from_uri_decodes_last_segment_and_handles_edges() {
        let cases = [
            (
                "percent-encoded",
                "file:///dir/my%20file%2B1.txt",
                Some("my file+1.txt"),
            ),
            (
                "trailing slashes",
                "file:///dir/note.txt///",
                Some("note.txt"),
            ),
            (
                "invalid percent falls back raw",
                "file:///dir/bad%ZZname.txt",
                Some("bad%ZZname.txt"),
            ),
            ("empty string", "", None),
            ("slashes only", "///", None),
        ];

        for (name, uri, expected) in cases {
            assert_eq!(
                filename_from_uri(uri).as_deref(),
                expected,
                "filename_from_uri case: {name}"
            );
        }
    }

    #[test]
    fn parse_file_uri_handles_localhost_percent_encoding_and_errors() {
        let valid_cases = [
            ("plain path", "file:///tmp/plain.txt", "/tmp/plain.txt"),
            (
                "percent space",
                "file:///tmp/my%20file.txt",
                "/tmp/my file.txt",
            ),
            (
                "mixed-case utf-8 escapes",
                "file:///tmp/a%20b%2f%3A%c3%A9",
                "/tmp/a b/:é",
            ),
            (
                "localhost authority",
                "file://localhost/tmp/note.txt",
                "/tmp/note.txt",
            ),
        ];

        for (name, uri, expected) in valid_cases {
            assert_eq!(
                parse_file_uri(uri),
                Ok(PathBuf::from(expected)),
                "valid URI case: {name}"
            );
        }

        let invalid_cases = [
            (
                "non-file scheme",
                "https://example.com/a.txt",
                "only file:// URIs are supported",
            ),
            (
                "remote host",
                "file://remotehost/a.txt",
                "only local file:// URIs are supported",
            ),
            (
                "localhost without slash",
                "file://localhost",
                "only local file:// URIs are supported",
            ),
            (
                "trailing percent",
                "file:///tmp/trailing%",
                "invalid percent-encoding",
            ),
            (
                "short percent",
                "file:///tmp/short%2",
                "invalid percent-encoding",
            ),
            (
                "bad high hex nibble",
                "file:///tmp/bad-hi%G0",
                "invalid percent-encoding",
            ),
            (
                "bad low hex nibble",
                "file:///tmp/bad-lo%0Z",
                "invalid percent-encoding",
            ),
            (
                "invalid utf-8 sequence",
                "file:///tmp/non-utf8%ff",
                "invalid percent-encoding",
            ),
        ];

        for (name, uri, expected_err) in invalid_cases {
            let err = parse_file_uri(uri).expect_err("invalid URI should fail");
            assert!(
                err.contains(expected_err),
                "invalid URI case `{name}`: expected `{expected_err}`, got `{err}`"
            );
        }
    }

    #[test]
    fn into_steering_message_preserves_block_order_and_rejects_empty() {
        let plain: PromptInput = serde_json::from_value(json!("switch to plan B")).expect("valid");
        let msg = plain.into_steering_message(1024).expect("steering message");
        assert_eq!(
            msg.content,
            vec![ContentBlock::Text {
                text: "switch to plan B".to_owned(),
            }]
        );

        let mixed: PromptInput = serde_json::from_value(json!([
            { "type": "text", "text": "line 1" },
            { "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" },
            { "type": "text", "text": "line 2" },
        ]))
        .expect("valid");
        let msg = mixed.into_steering_message(1024).expect("steering message");
        assert_eq!(
            msg.content,
            vec![
                ContentBlock::Text {
                    text: "line 1".to_owned(),
                },
                ContentBlock::Attachment {
                    media_type: "image/png".to_owned(),
                    filename: None,
                    source: AttachmentSource::Base64 {
                        data: "aGVsbG8=".to_owned(),
                    },
                },
                ContentBlock::Text {
                    text: "line 2".to_owned(),
                },
            ]
        );

        let attachment_only: PromptInput = serde_json::from_value(json!([
            { "type": "image", "data": "aGVsbG8=", "mimeType": "image/png" },
        ]))
        .expect("valid");
        let msg = attachment_only
            .into_steering_message(1024)
            .expect("attachment-only steering message");
        assert_eq!(
            msg.content,
            vec![ContentBlock::Attachment {
                media_type: "image/png".to_owned(),
                filename: None,
                source: AttachmentSource::Base64 {
                    data: "aGVsbG8=".to_owned(),
                },
            }]
        );

        for empty_payload in [
            json!("   "),
            json!([]),
            json!([{ "type": "text", "text": "  \n " }]),
        ] {
            let input: PromptInput = serde_json::from_value(empty_payload).expect("valid");
            let err = input
                .into_steering_message(1024)
                .expect_err("empty steering prompt must fail");
            assert!(err.contains("empty"), "unexpected error: {err}");
        }
    }
}
