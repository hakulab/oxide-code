use std::path::PathBuf;

use ox_core::attachments::load_attachment_from_path;
use ox_core::config::AttachmentsConfig;
use ox_core::message::{AttachmentSource, ContentBlock};
use serde::Deserialize;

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
    if decoded.is_empty() {
        return Err(format!("empty file path in URI `{uri}`"));
    }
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

    use super::{
        PromptBlock, PromptInput, filename_from_uri, hex_nibble, parse_file_uri, percent_decode_uri,
    };

    #[test]
    fn embedded_resource_blob_defaults_mime_type_to_octet_stream_and_rejects_both_fields() {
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

        let blocks = fallback.into_content_blocks().expect("valid block");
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

        let both: PromptBlock = serde_json::from_value(json!({
            "type": "resource",
            "resource": {
                "uri": "file:///tmp/ambiguous.txt",
                "text": "hello",
                "blob": "aGVsbG8="
            }
        }))
        .expect("valid prompt block");

        let err = both
            .into_content_block()
            .expect_err("resource with both text and blob must fail");
        assert!(err.contains("exactly one of `text` or `blob`"));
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
            .into_content_block()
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

        let missing_uri = format!("file://{}", dir.path().join("missing.png").display());
        let missing: PromptBlock = serde_json::from_value(json!({
            "type": "resource_link",
            "uri": missing_uri
        }))
        .expect("valid resource_link");

        let err = missing
            .into_content_block()
            .expect_err("missing file must error");
        assert!(err.contains("missing.png"));
    }

    #[test]
    fn filename_from_uri_decodes_last_segment_and_handles_edges() {
        assert_eq!(
            filename_from_uri("file:///dir/my%20file%2B1.txt"),
            Some("my file+1.txt".to_owned())
        );
        assert_eq!(
            filename_from_uri("file:///dir/note.txt///"),
            Some("note.txt".to_owned())
        );
        assert_eq!(
            filename_from_uri("file:///dir/bad%ZZname.txt"),
            Some("bad%ZZname.txt".to_owned())
        );
        assert_eq!(filename_from_uri(""), None);
        assert_eq!(filename_from_uri("///"), None);
    }

    #[test]
    fn parse_file_uri_handles_localhost_percent_encoding_and_errors() {
        assert_eq!(
            parse_file_uri("file:///tmp/my%20file.txt"),
            Ok(PathBuf::from("/tmp/my file.txt"))
        );
        assert_eq!(
            parse_file_uri("file://localhost/tmp/note.txt"),
            Ok(PathBuf::from("/tmp/note.txt"))
        );

        assert!(
            parse_file_uri("https://example.com/a.txt")
                .expect_err("non-file scheme")
                .contains("only file:// URIs are supported")
        );
        assert!(
            parse_file_uri("file://remotehost/a.txt")
                .expect_err("remote host")
                .contains("only local file:// URIs are supported")
        );
        assert!(
            parse_file_uri("file://localhost")
                .expect_err("missing leading slash")
                .contains("only local file:// URIs are supported")
        );
        assert!(
            parse_file_uri("file:///tmp/bad%ZZ.txt")
                .expect_err("invalid percent-encoding")
                .contains("invalid percent-encoding")
        );
        assert!(
            parse_file_uri("file:///tmp/%FF")
                .expect_err("invalid utf-8 percent-encoding")
                .contains("invalid percent-encoding")
        );
    }

    #[test]
    fn percent_decode_uri_decodes_valid_escapes_and_rejects_malformed_input() {
        assert_eq!(
            percent_decode_uri("plain.txt"),
            Some("plain.txt".to_owned())
        );
        assert_eq!(
            percent_decode_uri("a%20b%2f%3A%c3%A9"),
            Some("a b/:é".to_owned())
        );
        assert_eq!(percent_decode_uri("trailing%"), None);
        assert_eq!(percent_decode_uri("short%2"), None);
        assert_eq!(percent_decode_uri("bad-hi%G0"), None);
        assert_eq!(percent_decode_uri("bad-lo%0Z"), None);
        assert_eq!(percent_decode_uri("non-utf8%ff"), None);
    }

    #[test]
    fn hex_nibble_maps_hex_digits_and_rejects_other_bytes() {
        assert_eq!(hex_nibble(b'0'), Some(0));
        assert_eq!(hex_nibble(b'9'), Some(9));
        assert_eq!(hex_nibble(b'a'), Some(10));
        assert_eq!(hex_nibble(b'f'), Some(15));
        assert_eq!(hex_nibble(b'A'), Some(10));
        assert_eq!(hex_nibble(b'F'), Some(15));

        for byte in *b"/:@G`g " {
            assert_eq!(hex_nibble(byte), None, "byte {byte:#x} should be invalid");
        }
    }
}
