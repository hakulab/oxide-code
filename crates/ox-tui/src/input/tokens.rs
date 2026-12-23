//! Inline composer attachment tokens, span scanning, and submission block resolution.

use ox_core::attachments::{AttachmentLoadError, attachment_from_bytes};
use ox_core::message::ContentBlock;

use crate::style::config::TuiGlyphsConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InlineTokenSpan {
    pub(crate) start: usize,
    pub(crate) end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttachmentEntry {
    placeholder: String,
    block: ContentBlock,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AttachmentStore {
    next_id: usize,
    next_pasted_text_id: usize,
    entries: Vec<AttachmentEntry>,
}

impl AttachmentStore {
    pub(crate) const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn insert(&mut self, block: ContentBlock, glyphs: &TuiGlyphsConfig) -> String {
        self.next_id += 1;
        let id = self.next_id;
        let (icon, kind_label, sanitized_name) = match &block {
            ContentBlock::Attachment {
                media_type,
                filename,
                ..
            } => (
                glyphs.attachment_icon(media_type),
                attachment_kind_label(media_type),
                filename
                    .as_deref()
                    .and_then(crate::sanitize_single_line_text),
            ),
            _ => (glyphs.attachment.trim(), "File", None),
        };

        let prefix = if icon.is_empty() {
            format!("{kind_label} #{id}")
        } else {
            format!("{icon} {kind_label} #{id}")
        };
        let placeholder = match sanitized_name {
            Some(name) => format!("[{prefix}: {name}]"),
            None => format!("[{prefix}]"),
        };

        self.entries.push(AttachmentEntry {
            placeholder: placeholder.clone(),
            block,
        });
        placeholder
    }

    pub(crate) fn insert_pasted_text(
        &mut self,
        text: &str,
        max_bytes: usize,
        glyphs: &TuiGlyphsConfig,
    ) -> Result<String, AttachmentLoadError> {
        let next_n = self.next_pasted_text_id + 1;
        let block = attachment_from_bytes(
            text.as_bytes(),
            "text/plain",
            Some(format!("pasted-{next_n}.txt")),
            max_bytes,
        )?;
        self.next_pasted_text_id = next_n;
        Ok(self.insert(block, glyphs))
    }

    #[must_use]
    fn match_at(&self, rest: &str) -> Option<&AttachmentEntry> {
        self.entries
            .iter()
            .find(|entry| rest.starts_with(&entry.placeholder))
    }

    pub(crate) fn retain_referenced(&mut self, mut is_referenced: impl FnMut(&str) -> bool) {
        self.entries
            .retain(|entry| is_referenced(&entry.placeholder));
        if self.entries.is_empty() {
            self.next_id = 0;
            self.next_pasted_text_id = 0;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedSubmission {
    pub(crate) content: Vec<ContentBlock>,
    pub(crate) history_text: String,
}

/// Returns non-overlapping inline attachment token spans ordered by byte offset.
#[must_use]
pub(crate) fn find_inline_token_spans(
    text: &str,
    attachments: &AttachmentStore,
) -> Vec<InlineTokenSpan> {
    if attachments.is_empty() {
        return Vec::new();
    }

    let mut spans = Vec::new();
    let mut idx = 0;
    while idx < text.len() {
        let rest = &text[idx..];
        if let Some(entry) = attachments.match_at(rest) {
            let end = idx + entry.placeholder.len();
            spans.push(InlineTokenSpan { start: idx, end });
            idx = end;
        } else if let Some(ch) = rest.chars().next() {
            idx += ch.len_utf8();
        } else {
            break;
        }
    }
    spans
}

#[must_use]
pub(crate) fn span_containing(
    text: &str,
    cursor: usize,
    attachments: &AttachmentStore,
) -> Option<InlineTokenSpan> {
    find_inline_token_spans(text, attachments)
        .into_iter()
        .find(|span| span.start < cursor && cursor < span.end)
}

#[must_use]
pub(crate) fn span_for_backspace(
    text: &str,
    cursor: usize,
    attachments: &AttachmentStore,
) -> Option<InlineTokenSpan> {
    find_inline_token_spans(text, attachments)
        .into_iter()
        .find(|span| span.start < cursor && cursor <= span.end)
}

#[must_use]
pub(crate) fn span_for_delete(
    text: &str,
    cursor: usize,
    attachments: &AttachmentStore,
) -> Option<InlineTokenSpan> {
    find_inline_token_spans(text, attachments)
        .into_iter()
        .find(|span| span.start <= cursor && cursor < span.end)
}

/// Resolves raw composer input into ordered [`ContentBlock`]s and history text in one left-to-right
/// pass, stripping attachment placeholders from `history_text`.
#[must_use]
pub(crate) fn resolve_composer_blocks(
    raw: &str,
    attachments: &AttachmentStore,
) -> ResolvedSubmission {
    let mut content = Vec::new();
    let mut current_text = String::new();
    let mut history_text = String::with_capacity(raw.len());

    let mut idx = 0;
    while idx < raw.len() {
        let rest = &raw[idx..];
        if let Some(entry) = attachments.match_at(rest) {
            flush_text_block(&mut current_text, &mut content);
            content.push(entry.block.clone());
            idx += entry.placeholder.len();
        } else if let Some(ch) = rest.chars().next() {
            current_text.push(ch);
            history_text.push(ch);
            idx += ch.len_utf8();
        } else {
            break;
        }
    }
    flush_text_block(&mut current_text, &mut content);

    ResolvedSubmission {
        content,
        history_text,
    }
}

fn attachment_kind_label(media_type: &str) -> &'static str {
    let lower = media_type.trim().to_ascii_lowercase();
    if lower.starts_with("image/") {
        "Image"
    } else if lower == "application/pdf" {
        "PDF"
    } else if lower.starts_with("audio/") {
        "Audio"
    } else if lower.starts_with("video/") {
        "Video"
    } else {
        "File"
    }
}

fn flush_text_block(current_text: &mut String, content: &mut Vec<ContentBlock>) {
    if current_text.trim().is_empty() {
        current_text.clear();
    } else {
        content.push(ContentBlock::Text {
            text: std::mem::take(current_text),
        });
    }
}

#[cfg(test)]
mod tests {
    use ox_core::message::{AttachmentSource, ContentBlock};

    use super::{
        AttachmentStore, InlineTokenSpan, ResolvedSubmission, find_inline_token_spans,
        resolve_composer_blocks, span_containing, span_for_backspace, span_for_delete,
    };
    use crate::style::config::{TuiGlyphsConfig, load_builtin_tui_preset, resolve_tui_config};

    fn ascii_glyphs() -> TuiGlyphsConfig {
        let preset = load_builtin_tui_preset("ascii").expect("ascii preset");
        resolve_tui_config(None, Some(&preset), &toml::Table::new())
            .expect("resolve ascii preset")
            .glyphs
    }

    fn nerd_glyphs() -> TuiGlyphsConfig {
        let preset = load_builtin_tui_preset("nerd").expect("nerd preset");
        resolve_tui_config(None, Some(&preset), &toml::Table::new())
            .expect("resolve nerd preset")
            .glyphs
    }

    #[test]
    fn attachment_store_formats_kind_labels_case_insensitively() {
        let glyphs = ascii_glyphs();
        let mut store = AttachmentStore::default();
        let cases = [
            ("image/PNG", Some("diagram.png"), "[Image #1: diagram.png]"),
            ("APPLICATION/PDF", Some("spec.pdf"), "[PDF #2: spec.pdf]"),
            ("Audio/wav", Some("clip.wav"), "[Audio #3: clip.wav]"),
            ("VIDEO/mp4", Some("demo.mp4"), "[Video #4: demo.mp4]"),
            (
                "application/octet-stream",
                Some("dump.bin"),
                "[File #5: dump.bin]",
            ),
            ("image/webp", None, "[Image #6]"),
        ];

        for (media_type, filename, expected) in cases {
            let placeholder = store.insert(sample_attachment(media_type, filename), &glyphs);
            assert_eq!(placeholder, expected, "media_type={media_type}");
        }

        let non_attachment = store.insert(
            ContentBlock::Text {
                text: "fallback".to_owned(),
            },
            &glyphs,
        );
        assert_eq!(non_attachment, "[File #7]");
    }

    #[test]
    fn attachment_store_includes_preset_icons_for_default_and_nerd() {
        let default_glyphs = TuiGlyphsConfig::default();
        let mut default_store = AttachmentStore::default();
        assert_eq!(
            default_store.insert(
                sample_attachment("image/png", Some("shot.png")),
                &default_glyphs,
            ),
            "[◫ Image #1: shot.png]"
        );

        let nerd = nerd_glyphs();
        let mut nerd_store = AttachmentStore::default();
        assert_eq!(
            nerd_store.insert(sample_attachment("image/png", Some("shot.png")), &nerd),
            "[\u{f03e} Image #1: shot.png]"
        );
        assert_eq!(
            nerd_store
                .insert_pasted_text("log", 1024, &nerd)
                .expect("pasted text"),
            "[\u{f15c} File #2: pasted-1.txt]"
        );
        assert_eq!(
            nerd_store.insert(sample_attachment("application/pdf", Some("a.pdf")), &nerd),
            "[\u{f1c1} PDF #3: a.pdf]"
        );
        assert_eq!(
            nerd_store.insert(sample_attachment("audio/wav", Some("a.wav")), &nerd),
            "[\u{f001} Audio #4: a.wav]"
        );
        assert_eq!(
            nerd_store.insert(sample_attachment("video/mp4", Some("a.mp4")), &nerd),
            "[\u{f03d} Video #5: a.mp4]"
        );
        assert_eq!(
            nerd_store.insert(
                sample_attachment("application/octet-stream", Some("a.bin")),
                &nerd,
            ),
            "[\u{f0c6} File #6: a.bin]"
        );
    }

    #[test]
    fn attachment_store_sanitizes_filenames() {
        let glyphs = ascii_glyphs();
        let mut store = AttachmentStore::default();
        let cases = [
            (
                "ansi escape",
                Some(concat!("\x1b[31m", "red.png\x1b[0m")),
                "[Image #1: red.png]",
            ),
            (
                "osc sequence",
                Some("shot\x1b]0;title\x07.png"),
                "[Image #2: shot.png]",
            ),
            ("tabs", Some("a\tb.png"), "[Image #3: a b.png]"),
            (
                "newlines",
                Some("line1\r\nline2\n.png"),
                "[Image #4: line1 line2 .png]",
            ),
            ("whitespace only", Some("  \t\r\n  "), "[Image #5]"),
            ("empty filename", Some(""), "[Image #6]"),
            ("only ansi", Some("\x1b[32m\x1b[0m"), "[Image #7]"),
        ];

        for (label, filename, expected) in cases {
            let placeholder = store.insert(sample_attachment("image/png", filename), &glyphs);
            assert_eq!(placeholder, expected, "case `{label}`");
        }
    }

    #[test]
    fn attachment_store_monotonic_ids_and_prune_reset() {
        let glyphs = ascii_glyphs();
        let mut store = AttachmentStore::default();
        let first = store.insert(sample_attachment("image/png", Some("a.png")), &glyphs);
        let second = store.insert(sample_attachment("image/png", Some("b.png")), &glyphs);
        assert_eq!(first, "[Image #1: a.png]");
        assert_eq!(second, "[Image #2: b.png]");

        store.retain_referenced(|placeholder| placeholder == second);
        assert!(!store.is_empty());
        let third = store.insert(sample_attachment("image/png", Some("c.png")), &glyphs);
        assert_eq!(third, "[Image #3: c.png]");

        store.retain_referenced(|_| false);
        assert!(store.is_empty());
        let reset = store.insert(sample_attachment("image/png", Some("d.png")), &glyphs);
        assert_eq!(reset, "[Image #1: d.png]");
    }

    #[test]
    fn span_helpers_detect_attachment_boundaries() {
        let glyphs = ascii_glyphs();
        let mut attachments = AttachmentStore::default();

        let paste_chip = attachments
            .insert_pasted_text(&"x".repeat(20), 1024, &glyphs)
            .expect("insert pasted text");
        assert_eq!(paste_chip, "[File #1: pasted-1.txt]");
        let att_chip =
            attachments.insert(sample_attachment("image/png", Some("shot.png")), &glyphs);

        let text = format!("hi {paste_chip} mid {att_chip} end");
        let paste_start = "hi ".len();
        let paste_end = paste_start + paste_chip.len();
        let att_start = paste_end + " mid ".len();
        let att_end = att_start + att_chip.len();

        let paste_span = InlineTokenSpan {
            start: paste_start,
            end: paste_end,
        };
        let att_span = InlineTokenSpan {
            start: att_start,
            end: att_end,
        };

        assert_eq!(
            find_inline_token_spans(&text, &attachments),
            vec![paste_span, att_span]
        );
        assert_eq!(
            span_containing(&text, paste_start + 1, &attachments),
            Some(paste_span)
        );
        assert_eq!(span_containing(&text, paste_start, &attachments), None);
        assert_eq!(span_containing(&text, paste_end, &attachments), None);
        assert_eq!(
            span_containing(&text, att_start + 3, &attachments),
            Some(att_span)
        );
        assert_eq!(
            span_for_backspace(&text, paste_end, &attachments),
            Some(paste_span)
        );
        assert_eq!(
            span_for_backspace(&text, paste_start + 1, &attachments),
            Some(paste_span)
        );
        assert_eq!(span_for_backspace(&text, paste_start, &attachments), None);
        assert_eq!(
            span_for_delete(&text, att_start, &attachments),
            Some(att_span)
        );
        assert_eq!(
            span_for_delete(&text, att_start + 3, &attachments),
            Some(att_span)
        );
        assert_eq!(span_for_delete(&text, att_end, &attachments), None);
    }

    #[test]
    fn multibyte_utf8_prompt_and_filename_preserve_token_spans_and_blocks() {
        let glyphs = ascii_glyphs();
        let mut attachments = AttachmentStore::default();
        let img = sample_attachment("image/png", Some("截图🎉.png"));
        let att_chip = attachments.insert(img.clone(), &glyphs);
        assert_eq!(att_chip, "[Image #1: 截图🎉.png]");

        let paste_body = "日志第一行\n日志第二行\n日志第三行";
        let paste_chip = attachments
            .insert_pasted_text(paste_body, 1024, &glyphs)
            .expect("insert pasted text");
        assert_eq!(paste_chip, "[File #2: pasted-1.txt]");

        let raw = format!("看看 {att_chip} 和 {paste_chip} 🚀");
        let att_start = "看看 ".len();
        let att_end = att_start + att_chip.len();
        let paste_start = att_end + " 和 ".len();
        let paste_end = paste_start + paste_chip.len();

        let spans = find_inline_token_spans(&raw, &attachments);
        assert_eq!(
            spans,
            vec![
                InlineTokenSpan {
                    start: att_start,
                    end: att_end,
                },
                InlineTokenSpan {
                    start: paste_start,
                    end: paste_end,
                },
            ]
        );
        assert_eq!(
            span_containing(&raw, att_start + "[Image #1: ".len(), &attachments),
            Some(spans[0])
        );

        let resolved = resolve_composer_blocks(&raw, &attachments);
        assert_eq!(resolved.history_text, "看看  和  🚀");
        assert_eq!(resolved.content.len(), 5);
        assert_eq!(
            resolved.content[0],
            ContentBlock::Text {
                text: "看看 ".to_owned(),
            }
        );
        assert_eq!(resolved.content[1], img);
        assert_eq!(
            resolved.content[2],
            ContentBlock::Text {
                text: " 和 ".to_owned(),
            }
        );
        assert!(matches!(
            &resolved.content[3],
            ContentBlock::Attachment {
                media_type,
                filename: Some(name),
                ..
            } if media_type == "text/plain" && name == "pasted-1.txt"
        ));
        assert_eq!(
            resolved.content[4],
            ContentBlock::Text {
                text: " 🚀".to_owned(),
            }
        );
    }

    #[test]
    fn resolve_composer_blocks_preserves_interleaved_order_and_drops_whitespace_only_gaps() {
        let glyphs = ascii_glyphs();
        let mut attachments = AttachmentStore::default();
        let img_a = sample_attachment("image/png", Some("a.png"));
        let img_b = sample_attachment("image/png", Some("b.png"));
        let chip_a = attachments.insert(img_a.clone(), &glyphs);
        let chip_b = attachments.insert(img_b.clone(), &glyphs);

        let raw = format!("Compare {chip_a}   {chip_b}!");
        let resolved = resolve_composer_blocks(&raw, &attachments);

        assert_eq!(
            resolved,
            ResolvedSubmission {
                content: vec![
                    ContentBlock::Text {
                        text: "Compare ".to_owned(),
                    },
                    img_a,
                    img_b,
                    ContentBlock::Text {
                        text: "!".to_owned(),
                    },
                ],
                history_text: "Compare    !".to_owned(),
            }
        );
    }

    fn sample_attachment(media_type: &str, filename: Option<&str>) -> ContentBlock {
        ContentBlock::Attachment {
            media_type: media_type.to_owned(),
            filename: filename.map(str::to_owned),
            source: AttachmentSource::Base64 {
                data: "aGVsbG8=".to_owned(),
            },
        }
    }
}
