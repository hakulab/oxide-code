use std::collections::BTreeMap;

use serde_json::json;

use super::*;
use crate::catalog::InputModality;
use crate::message::Role;
use crate::plugin::{PluginManifest, RpcError};
use crate::test_support::{ScriptedPlugin, ScriptedReply, test_catalog_model, test_manifest};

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
        attachment_converters: patterns.into_iter().map(str::to_owned).collect(),
        ..test_manifest(name)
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
fn infer_media_type_sniffs_magic_bytes_before_extension() {
    let ftyp = |brand: &[u8; 4]| {
        let mut buf = [0, 0, 0, 0x18, b'f', b't', b'y', b'p', 0, 0, 0, 0];
        buf[8..12].copy_from_slice(brand);
        buf
    };
    let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00];
    let jpeg = [0xFF, 0xD8, 0xFF, 0xE0];
    let mp3_frame = [0xFF, 0xFB, 0x90, 0x00];
    let mp4 = ftyp(b"isom");
    let m4a = ftyp(b"M4A ");
    let mov = ftyp(b"qt  ");
    let unknown_ftyp = ftyp(b"\x80\x81\x82\x83");

    let cases: [(&str, Option<&str>, &[u8], &str); 12] = [
        ("png beats txt ext", Some("misnamed.txt"), &png, "image/png"),
        ("jpeg", None, &jpeg, "image/jpeg"),
        ("gif", None, b"GIF89a...", "image/gif"),
        ("webp", None, b"RIFF\x00\x00\x00\x00WEBP", "image/webp"),
        ("pdf", None, b"%PDF-1.7\n", "application/pdf"),
        ("wav", None, b"RIFF\x00\x00\x00\x00WAVE", "audio/wav"),
        ("mp3 id3", None, b"ID3\x03\x00", "audio/mpeg"),
        ("mp3 frame sync", None, &mp3_frame, "audio/mpeg"),
        ("mp4 ftyp", None, &mp4, "video/mp4"),
        ("m4a ftyp", None, &m4a, "audio/mp4"),
        ("quicktime ftyp", None, &mov, "video/quicktime"),
        (
            "unknown ftyp binary",
            Some("clip.bin"),
            &unknown_ftyp,
            "application/octet-stream",
        ),
    ];

    for (label, path, bytes, expected) in cases {
        assert_eq!(
            infer_media_type(path.map(Path::new), bytes),
            expected,
            "case `{label}`"
        );
    }
}

#[test]
fn infer_media_type_falls_back_to_extension_and_utf8_heuristic() {
    let cases: [(&str, Option<&str>, &[u8], &str); 5] = [
        (
            "uppercase svg",
            Some("diagram.SVG"),
            b"<svg/>",
            "image/svg+xml",
        ),
        ("markdown", Some("notes.md"), b"# title", "text/markdown"),
        (
            "unknown ext valid utf-8",
            Some("data.unknown"),
            b"plain utf-8 text",
            "text/plain",
        ),
        (
            "unknown ext invalid utf-8",
            Some("blob.unknown"),
            &[0xFF, 0xFE, 0x00, 0x80],
            "application/octet-stream",
        ),
        (
            "no path invalid utf-8",
            None,
            &[0x80, 0x81],
            "application/octet-stream",
        ),
    ];

    for (label, path, bytes, expected) in cases {
        assert_eq!(
            infer_media_type(path.map(Path::new), bytes),
            expected,
            "case `{label}`"
        );
    }
}

#[test]
fn load_attachment_from_path_loads_file_and_rejects_oversized_or_directory() {
    let dir = tempfile::TempDir::new().expect("create temp dir");
    let file = dir.path().join("hello.png");
    let png_bytes = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x01];
    std::fs::write(&file, png_bytes).expect("write png");
    let empty = dir.path().join("empty.txt");
    std::fs::write(&empty, b"").expect("write empty file");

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
    assert!(load_attachment_from_path(&empty, 0).is_ok());

    assert!(matches!(
        load_attachment_from_path(&file, 4),
        Err(AttachmentLoadError::TooLarge {
            path: Some(ref p),
            size_bytes: 9,
            max_bytes: 4,
        }) if p == &file
    ));
    assert!(matches!(
        load_attachment_from_path(&file, 0),
        Err(AttachmentLoadError::TooLarge {
            path: Some(ref p),
            size_bytes: 9,
            max_bytes: 0,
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
    assert!(attachment_from_bytes(b"", "text/plain", None, 0).is_ok());

    assert!(matches!(
        attachment_from_bytes(b"hello!", "text/plain", None, 5),
        Err(AttachmentLoadError::TooLarge {
            path: None,
            size_bytes: 6,
            max_bytes: 5,
        })
    ));
    assert!(matches!(
        attachment_from_bytes(b"a", "text/plain", None, 0),
        Err(AttachmentLoadError::TooLarge {
            path: None,
            size_bytes: 1,
            max_bytes: 0,
        })
    ));
}

#[test]
fn media_type_matching_handles_exact_wildcards_and_params() {
    let cases = [
        (
            "exact case-insensitive with params",
            "image/png",
            "IMAGE/PNG; charset=binary",
            true,
        ),
        ("type wildcard", "video/*", "video/mp4", true),
        ("catchall slash", "*/*", "application/pdf", true),
        ("catchall star", "*", "audio/mpeg", true),
        ("mismatched type wildcard", "image/*", "video/mp4", false),
        ("empty pattern", "", "image/png", false),
        ("malformed pattern", "invalid", "image/png", false),
    ];

    for (label, pattern, media_type, expected) in cases {
        assert_eq!(
            media_type_matches(pattern, media_type),
            expected,
            "case `{label}`"
        );
    }
}

#[test]
fn decoded_base64_len_handles_short_padded_and_no_padding_inputs() {
    let cases = [
        ("empty", "", 0),
        ("single pad", "=", 0),
        ("double pad", "==", 0),
        ("padded 5 bytes", "aGVsbG8=", 5),
        ("no padding 5 bytes", "aGVsbG8", 5),
        ("padded 1 byte", "YQ==", 1),
        ("padded 2 bytes", "YWI=", 2),
    ];

    for (label, encoded, expected) in cases {
        assert_eq!(decoded_base64_len(encoded), expected, "case `{label}`");
    }
}

#[test]
fn effective_max_bytes_takes_stricter_of_config_and_model() {
    let cases = [
        ("config stricter than model", 1024, Some(4096), 1024),
        ("model stricter than config", 4096, Some(1024), 1024),
        ("model unset uses config", 2048, None, 2048),
        ("zero config limit wins", 0, Some(4096), 0),
    ];

    for (label, config_max, model_max, expected) in cases {
        let model = test_catalog_model(vec![InputModality::Text, InputModality::Image], model_max);
        let cfg = AttachmentsConfig {
            policy: AttachmentPolicy::Auto,
            max_bytes: config_max,
            converters: BTreeMap::new(),
        };
        let resolver = AttachmentResolver::new(cfg, model);
        assert_eq!(resolver.effective_max_bytes(), expected, "case `{label}`");
    }
}

#[tokio::test]
async fn auto_policy_passes_through_native_and_converts_unsupported_or_oversized() {
    let model = test_catalog_model(vec![InputModality::Text, InputModality::Image], None);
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

    let small_img = base64_attachment("image/png", "aGVsbG8=");
    let out = resolver.resolve_block(&small_img).await.unwrap();
    assert_eq!(out, vec![small_img]);

    let pdf = base64_attachment("application/pdf", "aGVsbG8=");
    let out = resolver.resolve_block(&pdf).await.unwrap();
    assert_eq!(
        out,
        vec![ContentBlock::Text {
            text: "converted text".into(),
        }]
    );

    let big_img = base64_attachment("image/png", "aGVsbG8gd29ybGQh");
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
    let model = test_catalog_model(vec![InputModality::Text, InputModality::Image], Some(4));
    let resolver = AttachmentResolver::new(AttachmentsConfig::default(), model);

    let pdf = base64_attachment("application/pdf", "aGVsbG8=");
    assert!(matches!(
        resolver.resolve_block(&pdf).await,
        Err(AttachmentError::Unsupported { .. })
    ));

    let big_img = base64_attachment("image/png", "aGVsbG8=");
    assert!(matches!(
        resolver.resolve_block(&big_img).await,
        Err(AttachmentError::TooLarge {
            size_bytes: 5,
            max_bytes: 4,
            ..
        })
    ));

    let zero_resolver = AttachmentResolver::new(
        AttachmentsConfig {
            policy: AttachmentPolicy::Auto,
            max_bytes: 0,
            converters: BTreeMap::new(),
        },
        test_catalog_model(vec![InputModality::Text, InputModality::Image], None),
    );
    let one_byte_img = base64_attachment("image/png", "YQ==");
    assert!(matches!(
        zero_resolver.resolve_block(&one_byte_img).await,
        Err(AttachmentError::TooLarge {
            size_bytes: 1,
            max_bytes: 0,
            ..
        })
    ));
}

#[tokio::test]
async fn native_only_policy_never_invokes_plugins() {
    let model = test_catalog_model(vec![InputModality::Text, InputModality::Image], None);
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
    let model = test_catalog_model(vec![InputModality::Text, InputModality::Image], None);
    let img_plugin = converter_plugin("img-ocr", vec!["image/png"], "ocr text").await;
    let plugins = Arc::new(PluginManager::from_clients(vec![img_plugin]));
    let cfg = AttachmentsConfig {
        policy: AttachmentPolicy::PluginFirst,
        max_bytes: 64,
        converters: BTreeMap::new(),
    };
    let resolver = AttachmentResolver::new(cfg, model).with_plugins(plugins);

    let png = base64_attachment("image/png", "aGVsbG8=");
    let out = resolver.resolve_block(&png).await.unwrap();
    assert_eq!(
        out,
        vec![ContentBlock::Text {
            text: "ocr text".into(),
        }]
    );

    let jpeg = base64_attachment("image/jpeg", "aGVsbG8=");
    let out = resolver.resolve_block(&jpeg).await.unwrap();
    assert_eq!(out, vec![jpeg]);
}

#[tokio::test]
async fn error_policy_rejects_non_text_and_allows_text_within_limit() {
    let model = test_catalog_model(vec![InputModality::Text, InputModality::Image], None);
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
async fn converter_override_selects_configured_plugin() {
    let model = test_catalog_model(vec![InputModality::Text], None);
    let default_converter =
        converter_plugin("default-converter", vec!["application/pdf"], "default").await;
    let custom_converter = converter_plugin("custom-converter", vec![], "custom").await;

    let plugins = Arc::new(PluginManager::from_clients(vec![
        default_converter,
        custom_converter,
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
}

#[tokio::test]
async fn converter_propagates_plugin_rpc_error() {
    let model = test_catalog_model(vec![InputModality::Text], None);
    let failing_manifest = PluginManifest {
        attachment_converters: vec!["video/*".into()],
        ..test_manifest("broken-converter")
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

    let plugins = Arc::new(PluginManager::from_clients(vec![failing_converter]));
    let resolver =
        AttachmentResolver::new(AttachmentsConfig::default(), model).with_plugins(plugins);

    let video = base64_attachment("video/mp4", "aGVsbG8=");
    assert!(matches!(
        resolver.resolve_block(&video).await,
        Err(AttachmentError::PluginConvert { ref plugin, .. }) if plugin == "broken-converter"
    ));
}

#[tokio::test]
async fn wildcard_override_prefers_type_wildcard_over_catchall() {
    let model = test_catalog_model(vec![InputModality::Text], None);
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
    let model = test_catalog_model(vec![InputModality::Text, InputModality::Image], None);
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
    let model = test_catalog_model(vec![InputModality::Text, InputModality::Image], Some(6));
    let empty_plugin = Arc::new(
        ScriptedPlugin::new(PluginManifest {
            attachment_converters: vec!["application/pdf".into()],
            ..test_manifest("empty-converter")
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
            attachment_converters: vec!["video/*".into()],
            ..test_manifest("bad-mime-converter")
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
            attachment_converters: vec!["audio/*".into()],
            ..test_manifest("big-out-converter")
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
