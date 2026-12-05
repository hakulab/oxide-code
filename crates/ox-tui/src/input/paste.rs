//! Bracketed paste normalization, long-paste folding chip storage, and pasted media path parsing.

use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;

use ox_core::attachments::infer_media_type;

/// Outcome of inserting pasted text into [`PasteStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PasteResult {
    /// Short paste inserted directly into the input buffer.
    Inline(String),
    /// Long paste folded into a compact placeholder chip.
    Folded(String),
}

/// Stored payload for a single folded paste chip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PasteChunk {
    /// Monotonically increasing identifier for this pasted chunk.
    pub(crate) id: usize,
    /// Placeholder chip text inserted into the input buffer.
    pub(crate) placeholder: String,
    /// Normalized raw pasted content.
    pub(crate) content: String,
}

/// Session-scoped store mapping folded paste placeholder chips back to raw text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PasteStore {
    next_id: usize,
    chunks: Vec<PasteChunk>,
}

impl PasteStore {
    /// Normalizes line endings and either returns inline text or stores a folded paste chip.
    pub(crate) fn insert(
        &mut self,
        text: String,
        max_lines: usize,
        max_chars: usize,
    ) -> PasteResult {
        let normalized = normalize_line_endings(text);
        let line_count = normalized.lines().count();
        let char_count = normalized.chars().count();

        if line_count <= max_lines && char_count <= max_chars {
            return PasteResult::Inline(normalized);
        }

        self.next_id += 1;
        let id = self.next_id;
        let placeholder = if line_count > max_lines {
            format!("[Pasted text #{id} +{line_count} lines]")
        } else {
            format!("[Pasted text #{id} +{char_count} chars]")
        };

        self.chunks.push(PasteChunk {
            id,
            placeholder: placeholder.clone(),
            content: normalized,
        });
        PasteResult::Folded(placeholder)
    }

    /// Replaces every stored placeholder chip in `text` with its raw pasted content in a single
    /// left-to-right pass so expanded content is never re-expanded by a later chunk.
    #[must_use]
    pub(crate) fn expand_all(&self, text: &str) -> String {
        if self.chunks.is_empty() {
            return text.to_owned();
        }
        let mut expanded = String::with_capacity(text.len());
        let mut idx = 0;
        while idx < text.len() {
            let rest = &text[idx..];
            if let Some(chunk) = self
                .chunks
                .iter()
                .find(|chunk| rest.starts_with(&chunk.placeholder))
            {
                expanded.push_str(&chunk.content);
                idx += chunk.placeholder.len();
            } else if let Some(ch) = rest.chars().next() {
                expanded.push(ch);
                idx += ch.len_utf8();
            } else {
                break;
            }
        }
        expanded
    }

    /// Returns the `(start, end)` byte span of a placeholder chip ending immediately at `cursor`.
    #[must_use]
    pub(crate) fn span_ending_at(&self, text: &str, cursor: usize) -> Option<(usize, usize)> {
        let before = text.get(..cursor)?;
        for chunk in &self.chunks {
            if before.ends_with(&chunk.placeholder) {
                return Some((cursor - chunk.placeholder.len(), cursor));
            }
        }
        None
    }

    /// Returns the `(start, end)` byte span of a placeholder chip starting immediately at `cursor`.
    #[must_use]
    pub(crate) fn span_starting_at(&self, text: &str, cursor: usize) -> Option<(usize, usize)> {
        let after = text.get(cursor..)?;
        for chunk in &self.chunks {
            if after.starts_with(&chunk.placeholder) {
                return Some((cursor, cursor + chunk.placeholder.len()));
            }
        }
        None
    }

    /// Clears all stored paste chunks and resets the chip counter.
    pub(crate) fn clear(&mut self) {
        self.chunks.clear();
        self.next_id = 0;
    }
}

fn normalize_line_endings(text: String) -> String {
    if !text.contains('\r') {
        return text;
    }
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Parses pasted text as one or more local media file paths (for example from drag-and-drop).
///
/// Supports whitespace- or newline-separated paths, single- and double-quoted paths,
/// backslash-escaped spaces, and `file://` URIs with percent-encoding. Returns a non-empty list
/// only when every token resolves to an existing regular file whose inferred MIME type is
/// `image/*`, `application/pdf`, `audio/*`, or `video/*`.
#[must_use]
pub(crate) fn parse_pasted_file_paths(text: &str) -> Vec<PathBuf> {
    let Some(tokens) = tokenize_pasted_paths(text) else {
        return Vec::new();
    };
    if tokens.is_empty() {
        return Vec::new();
    }

    let mut paths = Vec::with_capacity(tokens.len());
    for token in tokens {
        let Some(path) = parse_single_path_token(&token) else {
            return Vec::new();
        };
        if !is_attachable_media_file(&path) {
            return Vec::new();
        }
        paths.push(path);
    }
    paths
}

fn tokenize_pasted_paths(text: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut has_token = false;

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\'
                && let Some(&next) = chars.peek()
                && matches!(next, '"' | '\\')
            {
                current.push(chars.next().expect("peeked char"));
            } else {
                current.push(ch);
            }
            continue;
        }

        match ch {
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            '\\' => {
                has_token = true;
                if let Some(escaped) = chars.next() {
                    current.push(escaped);
                } else {
                    current.push('\\');
                }
            }
            c if c.is_whitespace() => {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            other => {
                has_token = true;
                current.push(other);
            }
        }
    }

    if in_single || in_double {
        return None;
    }
    if has_token {
        tokens.push(current);
    }
    Some(tokens)
}

fn parse_single_path_token(token: &str) -> Option<PathBuf> {
    if token.is_empty() {
        return None;
    }
    if let Some(rest) = token.strip_prefix("file://") {
        let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
        let decoded = percent_decode(path_part)?;
        return (!decoded.is_empty()).then(|| PathBuf::from(decoded));
    }
    Some(PathBuf::from(token))
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let hi = hex_val(*bytes.get(idx + 1)?)?;
            let lo = hex_val(*bytes.get(idx + 2)?)?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Decoded image payload extracted from a pasted `data:image/...;base64,...` URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PastedImageData {
    /// Validated MIME media type (`image/png`, `image/jpeg`, `image/webp`, or `image/gif`).
    pub(crate) media_type: &'static str,
    /// Suggested attachment filename matching `media_type`.
    pub(crate) filename: &'static str,
    /// Raw decoded image bytes.
    pub(crate) bytes: Vec<u8>,
}

/// Parses a pasted `data:image/(png|jpeg|webp|gif);base64,<payload>` URI, checking `max_bytes`
/// before allocating/decoding base64 and validating magic bytes against the declared image type.
///
/// Returns `None` when `text` is not a recognized image data URI (so ordinary text or snippet
/// examples fall through to normal text paste), `Some(Err(reason))` when the payload exceeds
/// `max_bytes`, and `Some(Ok(data))` when decoded and validated.
#[must_use]
pub(crate) fn parse_pasted_data_uri(
    text: &str,
    max_bytes: usize,
) -> Option<Result<PastedImageData, String>> {
    let trimmed = text.trim();
    if !trimmed
        .as_bytes()
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"data:"))
    {
        return None;
    }
    let (header, payload) = trimmed[5..].split_once(',')?;
    let (raw_mime, encoding) = header.split_once(';')?;
    if !encoding.trim().eq_ignore_ascii_case("base64") {
        return None;
    }

    let (media_type, filename) = match raw_mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => ("image/png", "pasted-image.png"),
        "image/jpeg" => ("image/jpeg", "pasted-image.jpg"),
        "image/webp" => ("image/webp", "pasted-image.webp"),
        "image/gif" => ("image/gif", "pasted-image.gif"),
        _ => return None,
    };

    let encoded_len = payload
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .count();
    if encoded_len == 0 {
        return None;
    }
    let max_encoded_len = max_bytes.div_ceil(3).saturating_mul(4);
    if encoded_len > max_encoded_len {
        return Some(Err(format!(
            "pasted image data URI exceeds max attachment size ({max_bytes} bytes)"
        )));
    }

    let mut compact = String::with_capacity(encoded_len);
    for ch in payload.chars() {
        if !ch.is_ascii_whitespace() {
            compact.push(ch);
        }
    }

    let bytes = BASE64_STANDARD.decode(&compact).ok()?;
    if bytes.len() > max_bytes {
        return Some(Err(format!(
            "pasted image ({} bytes) exceeds max attachment size ({max_bytes} bytes)",
            bytes.len()
        )));
    }
    let sniffed = infer_media_type(None, &bytes);
    if sniffed != media_type {
        return None;
    }

    Some(Ok(PastedImageData {
        media_type,
        filename,
        bytes,
    }))
}

/// Parses pasted text that looks like one or more local media file paths (for example from
/// drag-and-drop on a local workstation) that do not exist on the current host.
#[must_use]
pub(crate) fn parse_missing_local_media_paths(text: &str) -> Vec<PathBuf> {
    let trimmed = text.trim();
    if looks_like_windows_drive_path(trimmed) && !trimmed.contains(['\n', '\r']) {
        let path = PathBuf::from(trimmed);
        if has_media_extension(&path) && fs::metadata(&path).is_err() {
            return vec![path];
        }
        return Vec::new();
    }

    let Some(tokens) = tokenize_pasted_paths(text) else {
        return Vec::new();
    };
    if tokens.is_empty() {
        return Vec::new();
    }

    let mut paths = Vec::with_capacity(tokens.len());
    for token in tokens {
        let is_file_uri = token.starts_with("file://");
        let Some(path) = parse_single_path_token(&token) else {
            return Vec::new();
        };
        if !is_file_uri && !looks_like_local_path(&token) {
            return Vec::new();
        }
        if !has_media_extension(&path) {
            return Vec::new();
        }
        if fs::metadata(&path).is_ok() {
            return Vec::new();
        }
        paths.push(path);
    }
    paths
}

fn looks_like_windows_drive_path(token: &str) -> bool {
    let bytes = token.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn looks_like_local_path(token: &str) -> bool {
    token.starts_with('/')
        || token.starts_with("~/")
        || token.starts_with("./")
        || token.starts_with("../")
        || looks_like_windows_drive_path(token)
}

fn has_media_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "gif"
            | "pdf"
            | "svg"
            | "wav"
            | "mp3"
            | "mp4"
            | "mov"
            | "webm"
    )
}

fn is_attachable_media_file(path: &Path) -> bool {
    // Inspect metadata before opening so FIFOs and device nodes never block `File::open`.
    let Ok(pre_meta) = fs::metadata(path) else {
        return false;
    };
    if !pre_meta.is_file() {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let mut header = [0u8; 32];
    let Ok(read) = file.read(&mut header) else {
        return false;
    };
    let media_type = infer_media_type(Some(path), &header[..read]);
    media_type.starts_with("image/")
        || media_type == "application/pdf"
        || media_type.starts_with("audio/")
        || media_type.starts_with("video/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_paste_is_inline_and_normalizes_line_endings() {
        let mut store = PasteStore::default();
        let result = store.insert("line1\r\nline2\rline3".into(), 8, 500);
        assert_eq!(result, PasteResult::Inline("line1\nline2\nline3".into()));
        assert_eq!(
            store.expand_all("line1\nline2\nline3"),
            "line1\nline2\nline3"
        );
    }

    #[test]
    fn long_paste_by_lines_folds_and_expands() {
        let mut store = PasteStore::default();
        let content = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\r\n");

        let result = store.insert(content, 8, 500);
        assert_eq!(
            result,
            PasteResult::Folded("[Pasted text #1 +10 lines]".into())
        );

        let expected = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            store.expand_all("prefix [Pasted text #1 +10 lines] suffix"),
            format!("prefix {expected} suffix")
        );
    }

    #[test]
    fn long_paste_by_chars_folds_with_char_label() {
        let mut store = PasteStore::default();
        let content = "a".repeat(501);
        let result = store.insert(content.clone(), 8, 500);
        assert_eq!(
            result,
            PasteResult::Folded("[Pasted text #1 +501 chars]".into())
        );
        assert_eq!(store.expand_all("[Pasted text #1 +501 chars]"), content);
    }

    #[test]
    fn zero_fold_thresholds_fold_non_empty_pastes_and_keep_empty_inline() {
        let mut store = PasteStore::default();

        assert_eq!(
            store.insert(String::new(), 0, 0),
            PasteResult::Inline(String::new())
        );
        assert_eq!(
            store.insert("x".into(), 0, 0),
            PasteResult::Folded("[Pasted text #1 +1 lines]".into())
        );
        assert_eq!(
            store.insert("hello".into(), 0, 500),
            PasteResult::Folded("[Pasted text #2 +1 lines]".into())
        );
        assert_eq!(
            store.insert("hi".into(), 8, 0),
            PasteResult::Folded("[Pasted text #3 +2 chars]".into())
        );
        assert_eq!(
            store.expand_all(
                "[Pasted text #1 +1 lines] [Pasted text #2 +1 lines] [Pasted text #3 +2 chars]"
            ),
            "x hello hi"
        );
    }

    #[test]
    fn expand_all_does_not_re_expand_placeholders_inside_earlier_chunk() {
        let mut store = PasteStore::default();
        let first_content = "literal [Pasted text #2 +12 chars] text".to_owned();
        let second_content = "SECOND_CHUNK".to_owned();

        let PasteResult::Folded(chip1) = store.insert(first_content.clone(), 8, 10) else {
            panic!("expected first paste to fold");
        };
        let PasteResult::Folded(chip2) = store.insert(second_content.clone(), 8, 10) else {
            panic!("expected second paste to fold");
        };
        assert_eq!(chip2, "[Pasted text #2 +12 chars]");

        let input = format!("{chip1} | {chip2}");
        assert_eq!(
            store.expand_all(&input),
            format!("{first_content} | {second_content}")
        );
    }

    #[test]
    fn spans_detect_chip_boundaries_and_clear() {
        let mut store = PasteStore::default();
        let content = "x".repeat(20);
        let PasteResult::Folded(chip) = store.insert(content, 8, 10) else {
            panic!("expected folded paste");
        };

        let text = format!("hi {chip}");
        let start = "hi ".len();
        let end = text.len();

        assert_eq!(store.span_ending_at(&text, end), Some((start, end)));
        assert_eq!(store.span_starting_at(&text, start), Some((start, end)));

        store.clear();
        assert_eq!(store.expand_all(&chip), chip);
    }

    #[test]
    fn parse_pasted_file_paths_supports_single_multi_quoted_escaped_and_file_uris() {
        let dir = tempfile::TempDir::new().expect("create temp dir");
        let png = dir.path().join("diagram.png");
        let pdf = dir.path().join("my report.pdf");
        let audio = dir.path().join("clip.wav");
        let txt = dir.path().join("notes.txt");

        std::fs::write(&png, b"\x89PNG\r\n\x1a\nfake").expect("write png");
        std::fs::write(&pdf, b"%PDF-1.7\n").expect("write pdf");
        std::fs::write(&audio, b"RIFF\x00\x00\x00\x00WAVE").expect("write wav");
        std::fs::write(&txt, b"plain text").expect("write txt");

        // Single plain path
        assert_eq!(
            parse_pasted_file_paths(&png.display().to_string()),
            vec![png.clone()]
        );

        // Quoted path with space + newline-separated second path
        let multi = format!("'{}'\n\"{}\"", pdf.display(), audio.display());
        assert_eq!(parse_pasted_file_paths(&multi), vec![pdf.clone(), audio]);

        // Backslash-escaped space
        let escaped = pdf.display().to_string().replace(' ', "\\ ");
        assert_eq!(parse_pasted_file_paths(&escaped), vec![pdf.clone()]);

        // file:// URI with percent-encoded space
        let uri = format!("file://{}", pdf.display().to_string().replace(' ', "%20"));
        assert_eq!(parse_pasted_file_paths(&uri), vec![pdf]);

        // Text files remain normal text paste
        assert_eq!(
            parse_pasted_file_paths(&txt.display().to_string()),
            Vec::<PathBuf>::new()
        );

        // Mixed media + non-media or nonexistent path returns empty
        let mixed = format!("{} {}", png.display(), txt.display());
        assert_eq!(parse_pasted_file_paths(&mixed), Vec::<PathBuf>::new());
        assert_eq!(
            parse_pasted_file_paths("/nonexistent/file.png"),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            parse_pasted_file_paths("hello world"),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn parse_pasted_data_uri_decodes_valid_images_and_rejects_mismatches() {
        const LIMIT: usize = 1024;
        let png = b"\x89PNG\r\n\x1a\nfake-png";
        let png_uri = format!("data:image/png;base64,{}", BASE64_STANDARD.encode(png));
        assert_eq!(
            parse_pasted_data_uri(&png_uri, LIMIT),
            Some(Ok(PastedImageData {
                media_type: "image/png",
                filename: "pasted-image.png",
                bytes: png.to_vec(),
            }))
        );

        let jpeg = b"\xFF\xD8\xFF\xE0fake-jpg";
        let jpeg_b64 = BASE64_STANDARD.encode(jpeg);
        let wrapped = format!("  DATA:IMAGE/JPEG;BASE64,{jpeg_b64}\n");
        assert_eq!(
            parse_pasted_data_uri(&wrapped, LIMIT),
            Some(Ok(PastedImageData {
                media_type: "image/jpeg",
                filename: "pasted-image.jpg",
                bytes: jpeg.to_vec(),
            }))
        );

        let webp = b"RIFF\x00\x00\x00\x00WEBPfake";
        let webp_uri = format!("data:image/webp;base64,{}", BASE64_STANDARD.encode(webp));
        assert_eq!(
            parse_pasted_data_uri(&webp_uri, LIMIT),
            Some(Ok(PastedImageData {
                media_type: "image/webp",
                filename: "pasted-image.webp",
                bytes: webp.to_vec(),
            }))
        );

        let gif = b"GIF89a-fake";
        let gif_uri = format!("data:image/gif;base64,{}", BASE64_STANDARD.encode(gif));
        assert_eq!(
            parse_pasted_data_uri(&gif_uri, LIMIT),
            Some(Ok(PastedImageData {
                media_type: "image/gif",
                filename: "pasted-image.gif",
                bytes: gif.to_vec(),
            }))
        );

        assert_eq!(parse_pasted_data_uri("你好", LIMIT), None);
        assert_eq!(parse_pasted_data_uri("🎉🚀✨", LIMIT), None);
        assert_eq!(parse_pasted_data_uri("日本語テスト", LIMIT), None);

        let oversized_invalid_b64 = format!("data:image/png;base64,{}", "!".repeat(40));
        let err = parse_pasted_data_uri(&oversized_invalid_b64, 12)
            .expect("oversized data URI should return Err")
            .expect_err("expected size error");
        assert!(err.contains("exceeds max attachment size"));

        let bad_magic = format!("data:image/png;base64,{}", BASE64_STANDARD.encode(b"hello"));
        assert_eq!(parse_pasted_data_uri(&bad_magic, LIMIT), None);

        assert_eq!(
            parse_pasted_data_uri("data:image/png;base64,!!!", LIMIT),
            None
        );
        assert_eq!(
            parse_pasted_data_uri("data:image/png;base64,   ", LIMIT),
            None
        );
        assert_eq!(
            parse_pasted_data_uri("data:image/png;utf8,abc", LIMIT),
            None
        );
        assert_eq!(parse_pasted_data_uri("data:image/png", LIMIT), None);
        assert_eq!(parse_pasted_data_uri("data:image/png,abc", LIMIT), None);
        let decoded_over = parse_pasted_data_uri(
            &format!("data:image/png;base64,{}", BASE64_STANDARD.encode(b"123")),
            2,
        )
        .expect("decoded size error")
        .expect_err("expected size error");
        assert!(decoded_over.contains("exceeds max attachment size"));
        assert_eq!(
            parse_pasted_data_uri(
                &format!("data:text/plain;base64,{}", BASE64_STANDARD.encode(b"hi")),
                LIMIT,
            ),
            None
        );
    }

    #[test]
    fn parse_missing_local_media_paths_detects_nonexistent_media_paths() {
        let dir = tempfile::TempDir::new().expect("create temp dir");
        let existing_png = dir.path().join("exists.png");
        std::fs::write(&existing_png, b"\x89PNG\r\n\x1a\n").expect("write png");

        assert_eq!(
            parse_missing_local_media_paths("/Users/alice/Desktop/screenshot.png"),
            vec![PathBuf::from("/Users/alice/Desktop/screenshot.png")]
        );
        assert_eq!(
            parse_missing_local_media_paths("./local-shot.webp ~/other.gif"),
            vec![
                PathBuf::from("./local-shot.webp"),
                PathBuf::from("~/other.gif"),
            ]
        );
        assert_eq!(
            parse_missing_local_media_paths("file:///Users/alice/my%20doc.pdf"),
            vec![PathBuf::from("/Users/alice/my doc.pdf")]
        );
        assert_eq!(
            parse_missing_local_media_paths("C:\\Users\\alice\\photo.jpg"),
            vec![PathBuf::from("C:\\Users\\alice\\photo.jpg")]
        );
        assert_eq!(
            parse_missing_local_media_paths("C:\\Users\\alice\\notes.txt"),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            parse_missing_local_media_paths(&existing_png.display().to_string()),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            parse_missing_local_media_paths("   "),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            parse_missing_local_media_paths("'/unclosed.png"),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            parse_missing_local_media_paths("just some normal text"),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            parse_missing_local_media_paths("/nonexistent/notes.txt"),
            Vec::<PathBuf>::new()
        );
    }
}
