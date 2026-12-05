//! Structured rotating file logging with secret scrubbing for `ox`.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

use ox_core::xdg;

/// Environment variable that overrides the log filter (takes precedence over `RUST_LOG`).
const OX_LOG_ENV: &str = "OX_LOG";
/// Fallback environment variable for the log filter when `OX_LOG` is unset.
const RUST_LOG_ENV: &str = "RUST_LOG";
/// Environment variable that mirrors scrubbed logs to stderr in non-TUI modes.
const OX_LOG_STDERR_ENV: &str = "OX_LOG_STDERR";

/// Default `EnvFilter` directive: `info` for workspace crates, `warn` for dependencies.
const DEFAULT_LOG_FILTER: &str =
    "warn,ox=info,ox_core=info,ox_tui=info,ox_acp=info,ox_jsonrpc=info";

/// Maximum size in bytes of `ox.log` before rotating (5 MiB).
const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Number of rotated log backups retained (`ox.log.1`..`ox.log.3`).
const MAX_ROTATED_FILES: usize = 3;

const REDACTED: &str = "[REDACTED]";
const MIN_PREFIXED_KEY_SUFFIX_LEN: usize = 8;

/// Execution mode used to select logging destinations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogMode {
    /// Interactive TUI mode: strictly file-only so the ratatui alt-screen is never corrupted.
    Tui,
    /// Headless CLI or ACP mode: file logging plus optional stderr when `OX_LOG_STDERR` is set.
    Headless,
}

/// Initializes the global `tracing` subscriber for the selected execution mode.
///
/// Initialization degrades gracefully if the log directory cannot be resolved or opened, and is
/// a no-op if a global subscriber is already installed.
pub(crate) fn init(mode: LogMode) {
    let mirror_stderr = match mode {
        LogMode::Tui => false,
        LogMode::Headless => is_truthy_env(env::var_os(OX_LOG_STDERR_ENV).as_deref()),
    };

    let file_writer = default_log_path()
        .and_then(|path| RotatingFileWriter::open(path, MAX_LOG_FILE_BYTES, MAX_ROTATED_FILES).ok())
        .map(|writer| Arc::new(Mutex::new(writer)));

    if file_writer.is_none() && !mirror_stderr {
        return;
    }

    let filter = build_env_filter(
        env::var(OX_LOG_ENV).ok().as_deref(),
        env::var(RUST_LOG_ENV).ok().as_deref(),
    );
    let sink = ScrubbingLogSink {
        file: file_writer,
        mirror_stderr,
    };

    _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_target(true)
        .with_writer(sink)
        .try_init();
}

/// Returns the default log file path (`$XDG_STATE_HOME/ox/logs/ox.log`, falling back to
/// `~/.local/state/ox/logs/ox.log`).
fn default_log_path() -> Option<PathBuf> {
    xdg::state_home().map(|dir| dir.join("ox").join("logs").join("ox.log"))
}

fn build_env_filter(ox_log: Option<&str>, rust_log: Option<&str>) -> EnvFilter {
    let spec = ox_log
        .filter(|value| !value.trim().is_empty())
        .or_else(|| rust_log.filter(|value| !value.trim().is_empty()))
        .unwrap_or(DEFAULT_LOG_FILTER);

    EnvFilter::try_new(spec).unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER))
}

fn is_truthy_env(value: Option<&OsStr>) -> bool {
    let Some(raw) = value.and_then(OsStr::to_str) else {
        return false;
    };
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

#[derive(Clone)]
struct ScrubbingLogSink {
    file: Option<Arc<Mutex<RotatingFileWriter>>>,
    mirror_stderr: bool,
}

impl<'a> MakeWriter<'a> for ScrubbingLogSink {
    type Writer = ScrubbingLineWriter;

    fn make_writer(&'a self) -> Self::Writer {
        ScrubbingLineWriter {
            file: self.file.clone(),
            mirror_stderr: self.mirror_stderr,
            buf: Vec::with_capacity(256),
        }
    }
}

struct ScrubbingLineWriter {
    file: Option<Arc<Mutex<RotatingFileWriter>>>,
    mirror_stderr: bool,
    buf: Vec<u8>,
}

impl ScrubbingLineWriter {
    fn flush_prefix(&mut self, len: usize) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }

        let raw = String::from_utf8_lossy(&self.buf[..len]);
        let scrubbed = scrub_secrets(&raw);
        let bytes = scrubbed.as_bytes();

        let mut first_err = None;
        if let Some(file) = &self.file {
            let mut guard = file
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Err(err) = guard.write_all(bytes) {
                first_err = Some(err);
            }
        }

        if self.mirror_stderr {
            let mut stderr = io::stderr().lock();
            if let Err(err) = stderr.write_all(bytes)
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }

        self.buf.drain(..len);
        first_err.map_or(Ok(()), Err)
    }

    fn flush_buffer(&mut self) -> io::Result<()> {
        self.flush_prefix(self.buf.len())
    }
}

impl io::Write for ScrubbingLineWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(data);
        if let Some(last_nl) = self.buf.iter().rposition(|&b| b == b'\n') {
            self.flush_prefix(last_nl + 1)?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buffer()
    }
}

impl Drop for ScrubbingLineWriter {
    fn drop(&mut self) {
        _ = self.flush_buffer();
    }
}

/// Size-based rotating file writer keeping up to `max_backups` numbered backups (`<name>.1`..).
struct RotatingFileWriter {
    path: PathBuf,
    max_bytes: u64,
    max_backups: usize,
    file: Option<File>,
    current_size: u64,
}

impl RotatingFileWriter {
    /// Opens or creates `path` for appending, creating parent directories as needed.
    fn open(path: PathBuf, max_bytes: u64, max_backups: usize) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }

        let file = open_log_file(&path)?;
        let current_size = file.metadata().map_or(0, |meta| meta.len());

        Ok(Self {
            path,
            max_bytes,
            max_backups,
            file: Some(file),
            current_size,
        })
    }

    fn rotate_if_needed(&mut self, incoming_len: usize) -> io::Result<()> {
        let incoming = u64::try_from(incoming_len).unwrap_or(u64::MAX);
        if self.current_size == 0 || self.current_size.saturating_add(incoming) <= self.max_bytes {
            return Ok(());
        }

        if let Some(mut file) = self.file.take() {
            _ = file.flush();
        }

        if self.max_backups > 0 {
            let oldest = rotated_path(&self.path, self.max_backups);
            remove_if_exists(&oldest)?;

            for index in (1..self.max_backups).rev() {
                let src = rotated_path(&self.path, index);
                let dst = rotated_path(&self.path, index + 1);
                rename_if_exists(&src, &dst)?;
            }

            rename_if_exists(&self.path, &rotated_path(&self.path, 1))?;
        } else {
            remove_if_exists(&self.path)?;
        }

        self.current_size = 0;
        let file = open_log_file(&self.path)?;
        self.current_size = file.metadata().map_or(0, |meta| meta.len());
        self.file = Some(file);
        Ok(())
    }
}

impl io::Write for RotatingFileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.rotate_if_needed(buf.len())?;

        if self.file.is_none() {
            let file = open_log_file(&self.path)?;
            self.current_size = file.metadata().map_or(0, |meta| meta.len());
            self.file = Some(file);
        }

        let file = self
            .file
            .as_mut()
            .expect("rotating log file handle initialized before write");
        let written = file.write(buf)?;
        self.current_size = self
            .current_size
            .saturating_add(u64::try_from(written).unwrap_or(u64::MAX));
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = self.file.as_mut() {
            file.flush()?;
        }
        Ok(())
    }
}

fn open_log_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

fn rotated_path(base: &Path, index: usize) -> PathBuf {
    let mut name = OsString::from(base.as_os_str());
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn rename_if_exists(src: &Path, dst: &Path) -> io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Redacts common secret patterns (`x-api-key`, `x-goog-api-key`, `Authorization`, `Bearer ...`,
/// `sk-...`, `AIza...`) from a log line.
fn scrub_secrets(input: &str) -> String {
    let pass1 = scrub_named_headers(input);
    let pass2 = scrub_bearer_tokens(&pass1);
    scrub_prefixed_keys(&pass2)
}

fn scrub_named_headers(input: &str) -> String {
    const HEADERS: &[(&str, bool)] = &[
        ("authorization", true),
        ("x-api-key", false),
        ("x-goog-api-key", false),
    ];

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    let mut i = 0;

    while i < bytes.len() {
        let mut matched = None;
        for &(header, allow_scheme) in HEADERS {
            if matches_ascii_ignore_case_at(bytes, i, header) && is_boundary_before(bytes, i) {
                matched = Some((header.len(), allow_scheme));
                break;
            }
        }

        let Some((header_len, allow_scheme)) = matched else {
            i += 1;
            continue;
        };

        let mut pos = i + header_len;
        if pos < bytes.len() && matches!(bytes[pos], b'"' | b'\'') {
            pos += 1;
        }
        pos = skip_horizontal_ws(bytes, pos);
        if pos >= bytes.len() || !matches!(bytes[pos], b':' | b'=') {
            i += 1;
            continue;
        }
        pos += 1;
        pos = skip_horizontal_ws(bytes, pos);
        if pos >= bytes.len() {
            break;
        }

        if matches!(bytes[pos], b'"' | b'\'') {
            let quote = bytes[pos];
            let val_start = pos + 1;
            let mut val_end = val_start;
            while val_end < bytes.len()
                && bytes[val_end] != quote
                && bytes[val_end] != b'\n'
                && bytes[val_end] != b'\r'
            {
                val_end += 1;
            }
            if val_end > val_start {
                out.push_str(&input[cursor..val_start]);
                out.push_str(REDACTED);
                cursor = val_end;
                i = val_end;
                continue;
            }
        } else {
            let val_start = pos;
            let mut val_end = scan_value_token_end(bytes, val_start);
            if allow_scheme && val_end > val_start {
                let first_token = &input[val_start..val_end];
                if is_auth_scheme(first_token) {
                    let after_ws = skip_horizontal_ws(bytes, val_end);
                    let second_end = scan_value_token_end(bytes, after_ws);
                    if second_end > after_ws {
                        val_end = second_end;
                    }
                }
            }
            if val_end > val_start {
                out.push_str(&input[cursor..val_start]);
                out.push_str(REDACTED);
                cursor = val_end;
                i = val_end;
                continue;
            }
        }

        i += 1;
    }

    out.push_str(&input[cursor..]);
    out
}

fn scrub_bearer_tokens(input: &str) -> String {
    const BEARER: &str = "bearer";

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    let mut i = 0;

    while i < bytes.len() {
        if matches_ascii_ignore_case_at(bytes, i, BEARER) && is_boundary_before(bytes, i) {
            let after_word = i + BEARER.len();
            let val_start = skip_horizontal_ws(bytes, after_word);
            if val_start > after_word {
                let val_end = scan_value_token_end(bytes, val_start);
                if val_end > val_start && &input[val_start..val_end] != REDACTED {
                    out.push_str(&input[cursor..val_start]);
                    out.push_str(REDACTED);
                    cursor = val_end;
                    i = val_end;
                    continue;
                }
            }
        }
        i += 1;
    }

    out.push_str(&input[cursor..]);
    out
}

fn scrub_prefixed_keys(input: &str) -> String {
    const PREFIXES: &[&str] = &["sk-", "AIza"];

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0;
    let mut i = 0;

    while i < bytes.len() {
        let mut matched_prefix = None;
        for &prefix in PREFIXES {
            if bytes[i..].starts_with(prefix.as_bytes()) && is_boundary_before(bytes, i) {
                matched_prefix = Some(prefix.len());
                break;
            }
        }

        let Some(prefix_len) = matched_prefix else {
            i += 1;
            continue;
        };

        let suffix_start = i + prefix_len;
        let mut end = suffix_start;
        while end < bytes.len() && is_key_char(bytes[end]) {
            end += 1;
        }

        if end - suffix_start >= MIN_PREFIXED_KEY_SUFFIX_LEN {
            out.push_str(&input[cursor..i]);
            out.push_str(REDACTED);
            cursor = end;
            i = end;
        } else {
            i += 1;
        }
    }

    out.push_str(&input[cursor..]);
    out
}

fn matches_ascii_ignore_case_at(haystack: &[u8], pos: usize, needle: &str) -> bool {
    let needle_bytes = needle.as_bytes();
    haystack
        .get(pos..pos + needle_bytes.len())
        .is_some_and(|slice| slice.eq_ignore_ascii_case(needle_bytes))
}

fn is_boundary_before(bytes: &[u8], pos: usize) -> bool {
    pos == 0 || {
        let prev = bytes[pos - 1];
        !prev.is_ascii_alphanumeric() && prev != b'_' && prev != b'-'
    }
}

fn skip_horizontal_ws(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    pos
}

fn scan_value_token_end(bytes: &[u8], mut pos: usize) -> usize {
    while pos < bytes.len() && !is_value_delimiter(bytes[pos]) {
        pos += 1;
    }
    pos
}

fn is_value_delimiter(byte: u8) -> bool {
    byte.is_ascii_whitespace() || matches!(byte, b',' | b';' | b'"' | b'\'' | b'}' | b']' | b')')
}

fn is_key_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

fn is_auth_scheme(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "bearer" | "basic" | "token" | "digest" | "apikey"
    )
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::io::Write as _;
    use std::sync::{Arc, Mutex};

    use tempfile::TempDir;
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::fmt::MakeWriter as _;

    use super::{
        DEFAULT_LOG_FILTER, RotatingFileWriter, ScrubbingLogSink, build_env_filter, is_truthy_env,
        rotated_path, scrub_secrets,
    };

    #[test]
    fn rotating_file_writer_rotates_and_caps_backups() {
        let dir = TempDir::new().expect("create temp dir");
        let log_path = dir.path().join("logs").join("ox.log");
        let mut writer = RotatingFileWriter::open(log_path.clone(), 20, 3).expect("open writer");

        for i in 1..=5 {
            let line = format!("line-{i:02}-payload!!\n");
            assert_eq!(line.len(), 18);
            writer.write_all(line.as_bytes()).expect("write log line");
        }
        writer.flush().expect("flush writer");

        assert_eq!(
            fs::read_to_string(&log_path).expect("read active log"),
            "line-05-payload!!\n"
        );
        assert_eq!(
            fs::read_to_string(rotated_path(&log_path, 1)).expect("read backup 1"),
            "line-04-payload!!\n"
        );
        assert_eq!(
            fs::read_to_string(rotated_path(&log_path, 2)).expect("read backup 2"),
            "line-03-payload!!\n"
        );
        assert_eq!(
            fs::read_to_string(rotated_path(&log_path, 3)).expect("read backup 3"),
            "line-02-payload!!\n"
        );
        assert!(
            !rotated_path(&log_path, 4).exists(),
            "backup 4 must not exist when max_backups is 3"
        );
    }

    #[test]
    fn scrub_secrets_redacts_common_patterns_and_preserves_normal_text() {
        let cases = [
            (
                "openai/anthropic sk key",
                "request failed with key=sk-ant-api03-abcdef1234567890 in body",
                "request failed with key=[REDACTED] in body",
            ),
            (
                "google AIza key",
                "using AIzaSyDummyKey1234567890 for gemini",
                "using [REDACTED] for gemini",
            ),
            (
                "standalone bearer token",
                "header=\"Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig\"",
                "header=\"Bearer [REDACTED]\"",
            ),
            (
                "authorization header with bearer",
                "Authorization: Bearer tok_secret_12345678, retry=1",
                "Authorization: [REDACTED], retry=1",
            ),
            (
                "authorization header with basic",
                "authorization: Basic sampletoken1234==",
                "authorization: [REDACTED]",
            ),
            (
                "x-api-key header unquoted",
                "x-api-key: my-secret-api-key-999",
                "x-api-key: [REDACTED]",
            ),
            (
                "x-api-key json field",
                "{\"x-api-key\": \"sk-proj-1234567890abcdef\"}",
                "{\"x-api-key\": \"[REDACTED]\"}",
            ),
            (
                "x-goog-api-key header",
                "x-goog-api-key: google-secret-key-999",
                "x-goog-api-key: [REDACTED]",
            ),
            (
                "normal words containing sk- are untouched",
                "disk-space task-runner-12345678 foo-sk-1234567890 sk-short",
                "disk-space task-runner-12345678 foo-sk-1234567890 sk-short",
            ),
            (
                "utf-8 surrounding secret stays intact",
                "日志 sk-ant-api03-abcdef1234567890 完成",
                "日志 [REDACTED] 完成",
            ),
        ];

        for (label, input, expected) in cases {
            assert_eq!(scrub_secrets(input), expected, "case: {label}");
        }
    }

    #[test]
    fn scrubbing_sink_buffers_split_writes_and_writes_scrubbed_line() {
        let dir = TempDir::new().expect("create temp dir");
        let log_path = dir.path().join("ox.log");
        let file = Arc::new(Mutex::new(
            RotatingFileWriter::open(log_path.clone(), 4096, 3).expect("open rotating writer"),
        ));
        let sink = ScrubbingLogSink {
            file: Some(file),
            mirror_stderr: false,
        };

        let mut writer = sink.make_writer();
        writer
            .write_all(b"prefix\nAuthorization: Bea")
            .expect("write first chunk with embedded newline");
        writer
            .write_all(b"rer secret-1234\n")
            .expect("write second chunk");
        drop(writer);

        assert_eq!(
            fs::read_to_string(&log_path).expect("read log file"),
            "prefix\nAuthorization: [REDACTED]\n"
        );
    }

    #[test]
    fn env_filter_prefers_ox_log_then_rust_log_then_default() {
        let expected_default = EnvFilter::new(DEFAULT_LOG_FILTER).to_string();
        assert_eq!(
            build_env_filter(Some("ox=debug"), Some("ox=trace")).to_string(),
            "ox=debug"
        );
        assert_eq!(
            build_env_filter(Some("  "), Some("ox_core=debug")).to_string(),
            "ox_core=debug"
        );
        assert_eq!(build_env_filter(None, None).to_string(), expected_default);
        assert_eq!(
            build_env_filter(Some("not[valid"), None).to_string(),
            expected_default
        );
    }

    #[test]
    fn truthy_env_parses_expected_values() {
        assert!(is_truthy_env(Some(OsStr::new("1"))));
        assert!(is_truthy_env(Some(OsStr::new("TRUE"))));
        assert!(is_truthy_env(Some(OsStr::new("yes"))));
        assert!(is_truthy_env(Some(OsStr::new("on"))));
        assert!(!is_truthy_env(Some(OsStr::new("0"))));
        assert!(!is_truthy_env(Some(OsStr::new("false"))));
        assert!(!is_truthy_env(None));
    }
}
