//! Structured rotating file logging with secret scrubbing for `ox`.

use std::any::Any;
use std::borrow::Cow;
use std::cell::Cell;
use std::env;
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, TryLockError};

use file_rotate::compression::Compression;
use file_rotate::suffix::AppendCount;
use file_rotate::{ContentLimit, FileRotate};
use ox_sys::{fs as ox_fs, xdg};
use regex::Regex;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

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
const MAX_LOG_FILE_BYTES: usize = 5 * 1024 * 1024;
/// Number of rotated log backups retained (`ox.log.1`..`ox.log.3`).
const MAX_ROTATED_FILES: usize = 3;
/// GitHub issues URL shown in internal-bug panic guidance.
const ISSUES_URL: &str = "https://github.com/hakulab/oxide-code/issues";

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
        .and_then(|path| open_rotating_log(&path, MAX_LOG_FILE_BYTES, MAX_ROTATED_FILES).ok())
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

/// Returns the default log file path (`$XDG_STATE_HOME/ox/logs/ox.log`).
pub(crate) fn default_log_path() -> Option<PathBuf> {
    xdg::state_home().map(|dir| dir.join("ox").join("logs").join("ox.log"))
}

/// Installs a global panic hook that restores any active TUI terminal, records panics to `ox.log`,
/// and prints a concise internal-bug footer to stderr without writing to stdout.
pub(crate) fn install_panic_hook() {
    let log_path = default_log_path();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        ox_tui::restore_terminal_on_panic();
        if let Some(_guard) = PanicHookGuard::try_enter() {
            let message = panic_payload_message(info.payload());
            let location = panic_location(info.location());
            tracing::error!(panic = %message, location = %location, "ox panicked");
        }
        previous(info);
        let footer = format_panic_footer(log_path.as_deref());
        let mut stderr = io::stderr().lock();
        _ = writeln!(stderr, "{footer}");
    }));
}

thread_local! {
    static IN_PANIC_HOOK: Cell<bool> = const { Cell::new(false) };
}

struct PanicHookGuard;

impl PanicHookGuard {
    fn try_enter() -> Option<Self> {
        IN_PANIC_HOOK.with(|flag| (!flag.replace(true)).then_some(Self))
    }
}

impl Drop for PanicHookGuard {
    fn drop(&mut self) {
        IN_PANIC_HOOK.with(|flag| flag.set(false));
    }
}

fn panic_payload_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        msg
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.as_str()
    } else {
        "non-string panic payload"
    }
}

fn panic_location(location: Option<&Location<'_>>) -> String {
    location.map_or_else(
        || "unknown".to_owned(),
        |loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()),
    )
}

fn format_panic_footer(log_path: Option<&Path>) -> String {
    let target = log_path.map_or_else(
        || Cow::Borrowed("ox.log"),
        |path| Cow::Owned(path.display().to_string()),
    );
    format!(
        "This looks like an internal ox bug. Check {target} and run /feedback (or open an issue at {ISSUES_URL}) to report it."
    )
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
    file: Option<Arc<Mutex<FileRotate<AppendCount>>>>,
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
    file: Option<Arc<Mutex<FileRotate<AppendCount>>>>,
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
            if std::thread::panicking() {
                match file.try_lock() {
                    Ok(mut guard) => {
                        if let Err(err) = guard.write_all(bytes) {
                            first_err = Some(err);
                        }
                    }
                    Err(TryLockError::Poisoned(poisoned)) => {
                        if let Err(err) = poisoned.into_inner().write_all(bytes) {
                            first_err = Some(err);
                        }
                    }
                    Err(TryLockError::WouldBlock) => {}
                }
            } else {
                let mut guard = crate::lock_unpoisoned(file);
                if let Err(err) = guard.write_all(bytes) {
                    first_err = Some(err);
                }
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

/// Opens a size-based rotating log file with private (`0o700` dir / `0o600` file) permissions.
fn open_rotating_log(
    path: &Path,
    max_bytes: usize,
    max_backups: usize,
) -> io::Result<FileRotate<AppendCount>> {
    ox_fs::ensure_private_parent_dir(path)?;
    let mut options = OpenOptions::new();
    options.read(true).create(true).append(true).mode(0o600);
    let writer = FileRotate::new(
        path,
        AppendCount::new(max_backups),
        ContentLimit::Bytes(max_bytes),
        Compression::None,
        Some(options),
    );
    ox_fs::set_private_file_mode(path)?;
    Ok(writer)
}

// Matches quoted or unquoted `Authorization` header values, including optional auth schemes.
static AUTH_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)
        (?P<head>(?:^|[^A-Za-z0-9_-])authorization["']?[\ \t]*[:=][\ \t]*)
        (?:
            (?P<dq>")[^"\r\n]+
          | (?P<sq>')[^'\r\n]+
          | (?:(?:bearer|basic|token|digest|apikey)[\ \t]+)?(?:(?-i:\[REDACTED\])|[^\s,;"'\}\]\)]+)
        )
        "#,
    )
    .expect("valid auth header regex")
});

// Matches quoted or unquoted `x-api-key` and `x-goog-api-key` header values.
static API_KEY_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)
        (?P<head>(?:^|[^A-Za-z0-9_-])x-(?:goog-)?api-key["']?[\ \t]*[:=][\ \t]*)
        (?:
            (?P<dq>")[^"\r\n]+
          | (?P<sq>')[^'\r\n]+
          | (?-i:\[REDACTED\])
          | [^\s,;"'\}\]\)]+
        )
        "#,
    )
    .expect("valid api key header regex")
});

// Matches standalone `Bearer <token>` values without double-redacting `[REDACTED]`.
static BEARER_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)
        (?P<head>(?:^|[^A-Za-z0-9_-])bearer[\ \t]+)
        (?:(?-i:\[REDACTED\])|[^\s,;"'\}\]\)]+)
        "#,
    )
    .expect("valid bearer token regex")
});

// Matches `sk-...` and `AIza...` keys with at least 8 key characters after the prefix.
static PREFIXED_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?P<pre>^|[^A-Za-z0-9_-])(?:sk-|AIza)[A-Za-z0-9_-]{8,}")
        .expect("valid prefixed key regex")
});

/// Redacts common secret patterns (`x-api-key`, `x-goog-api-key`, `Authorization`, `Bearer ...`,
/// `sk-...`, `AIza...`) from a log line.
fn scrub_secrets(input: &str) -> Cow<'_, str> {
    let mut scrubbed = Cow::Borrowed(input);
    for (pattern, replacement) in [
        (&*AUTH_HEADER_RE, "${head}${dq}${sq}[REDACTED]"),
        (&*API_KEY_HEADER_RE, "${head}${dq}${sq}[REDACTED]"),
        (&*BEARER_TOKEN_RE, "${head}[REDACTED]"),
        (&*PREFIXED_KEY_RE, "${pre}[REDACTED]"),
    ] {
        if let Cow::Owned(updated) = pattern.replace_all(&scrubbed, replacement) {
            scrubbed = Cow::Owned(updated);
        }
    }
    scrubbed
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::panic::Location;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use tempfile::TempDir;
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::fmt::MakeWriter as _;

    use super::{
        DEFAULT_LOG_FILTER, ISSUES_URL, PanicHookGuard, ScrubbingLogSink, build_env_filter,
        format_panic_footer, is_truthy_env, open_rotating_log, panic_location,
        panic_payload_message, scrub_secrets,
    };

    #[test]
    fn panic_helpers_format_payload_location_footer_and_guard_nested_entry() {
        assert_eq!(panic_payload_message(&"static boom"), "static boom");
        assert_eq!(
            panic_payload_message(&String::from("owned boom")),
            "owned boom"
        );
        assert_eq!(panic_payload_message(&42_u32), "non-string panic payload");

        let caller = Location::caller();
        assert_eq!(
            panic_location(Some(caller)),
            format!("{}:{}:{}", caller.file(), caller.line(), caller.column())
        );
        assert_eq!(panic_location(None), "unknown");

        let with_path = format_panic_footer(Some(Path::new("/tmp/state/ox/logs/ox.log")));
        assert_eq!(
            with_path,
            format!(
                "This looks like an internal ox bug. Check /tmp/state/ox/logs/ox.log and run /feedback (or open an issue at {ISSUES_URL}) to report it."
            )
        );

        let without_path = format_panic_footer(None);
        assert_eq!(
            without_path,
            format!(
                "This looks like an internal ox bug. Check ox.log and run /feedback (or open an issue at {ISSUES_URL}) to report it."
            )
        );

        let outer = PanicHookGuard::try_enter();
        assert!(outer.is_some());
        assert!(PanicHookGuard::try_enter().is_none());
        drop(outer);
        assert!(PanicHookGuard::try_enter().is_some());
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
        let cases = [
            ("1", Some("1"), true),
            ("TRUE", Some("TRUE"), true),
            ("yes", Some("yes"), true),
            ("on", Some("on"), true),
            ("padded true", Some(" true "), true),
            ("0", Some("0"), false),
            ("false", Some("false"), false),
            ("empty", Some(""), false),
            ("none", None, false),
        ];

        for (label, raw, expected) in cases {
            assert_eq!(
                is_truthy_env(raw.map(OsStr::new)),
                expected,
                "truthy_env case: {label}"
            );
        }
    }

    #[test]
    fn scrubbing_sink_buffers_split_writes_and_writes_scrubbed_line() {
        let dir = TempDir::new().expect("create temp dir");
        let log_path = dir.path().join("ox.log");
        let file = Arc::new(Mutex::new(
            open_rotating_log(&log_path, 4096, 3).expect("open rotating writer"),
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
    fn open_rotating_log_sets_permissions_rotates_and_caps_backups() {
        let dir = TempDir::new().expect("create temp dir");
        let log_dir = dir.path().join("logs");
        let log_path = log_dir.join("ox.log");
        let mut writer = open_rotating_log(&log_path, 18, 3).expect("open writer");

        assert_mode(&log_dir, 0o700);
        assert_mode(&log_path, 0o600);

        for i in 1..=5 {
            let line = format!("line-{i:02}-payload!!\n");
            assert_eq!(line.len(), 18);
            writer.write_all(line.as_bytes()).expect("write log line");
        }
        writer.flush().expect("flush writer");

        assert_mode(&log_path, 0o600);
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
    fn open_rotating_log_tightens_existing_log_and_preserves_sticky_parent() {
        let dir = TempDir::new().expect("create temp dir");
        let sticky = dir.path().join("sticky");
        fs::create_dir(&sticky).expect("create sticky dir");
        fs::set_permissions(&sticky, fs::Permissions::from_mode(0o1777)).expect("chmod 1777");

        let log_path = sticky.join("ox.log");
        fs::write(&log_path, "existing\n").expect("write existing log");
        fs::set_permissions(&log_path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");

        let _writer = open_rotating_log(&log_path, 4096, 3).expect("open writer");

        assert_mode(&log_path, 0o600);
        let sticky_mode = fs::metadata(&sticky)
            .expect("sticky metadata")
            .permissions()
            .mode()
            & 0o1777;
        assert_eq!(sticky_mode, 0o1777);
    }

    #[test]
    fn scrub_secrets_redacts_common_patterns_and_preserves_normal_text() {
        let cases = [
            (
                "openai / anthropic sk key",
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
                r#"header="Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig""#,
                r#"header="Bearer [REDACTED]""#,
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
                r#"{"x-api-key": "sk-proj-1234567890abcdef"}"#,
                r#"{"x-api-key": "[REDACTED]"}"#,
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
            assert_eq!(scrub_secrets(expected), expected, "idempotent: {label}");
        }
    }

    fn assert_mode(path: &Path, expected: u32) {
        let actual = fs::metadata(path)
            .expect("path metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            actual,
            expected,
            "unexpected permissions on {}",
            path.display()
        );
    }

    fn rotated_path(base: &Path, index: usize) -> PathBuf {
        let mut name = OsString::from(base.as_os_str());
        name.push(format!(".{index}"));
        PathBuf::from(name)
    }
}
