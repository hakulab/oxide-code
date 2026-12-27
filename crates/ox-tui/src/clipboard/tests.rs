use std::io;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::unix::{
    UnixClipboardEnv, pick_preferred_image_mime, read_with as read_unix_clipboard_with,
    write_with as write_unix_clipboard_with,
};
use super::wsl::{
    IMAGE_SCRIPT as WSL_CLIPBOARD_IMAGE_SCRIPT, READ_SCRIPT as WSL_CLIPBOARD_READ_SCRIPT,
    WRITE_SCRIPT as WSL_CLIPBOARD_WRITE_SCRIPT, read_with as read_powershell_clipboard_with,
    write_with as write_wsl_clipboard_with,
};
use super::{
    ClipboardContent, CopySummary, OSC52_LARGE_PAYLOAD_BYTES, TerminalMultiplexer,
    copy_to_clipboard, decode_clipboard_image, detect_multiplexer_from, format_osc52_for,
    is_remote_session_from, is_ssh_session_from, read_clipboard_with, run_cli_capture,
    run_cli_capture_with_timeout, run_cli_stdin, run_cli_stdin_with_timeout,
};

#[test]
fn ssh_and_remote_session_detection() {
    assert!(!is_ssh_session_from(None));
    assert!(!is_ssh_session_from(Some("")));
    assert!(!is_ssh_session_from(Some("   ")));
    assert!(is_ssh_session_from(Some("10.0.0.2 54321 10.0.0.1 22")));

    assert!(!is_remote_session_from(None, None, None));
    assert!(!is_remote_session_from(Some(""), Some(" "), None));
    assert!(is_remote_session_from(
        Some("10.0.0.2 54321 10.0.0.1 22"),
        None,
        None
    ));
    assert!(is_remote_session_from(
        None,
        Some("10.0.0.2 54321 22"),
        None
    ));
    assert!(is_remote_session_from(None, None, Some("/dev/pts/3")));
}

#[test]
fn detect_multiplexer_handles_plain_tmux_and_screen() {
    assert_eq!(
        detect_multiplexer_from(None, None),
        TerminalMultiplexer::None
    );
    assert_eq!(
        detect_multiplexer_from(Some(""), Some("")),
        TerminalMultiplexer::None
    );
    assert_eq!(
        detect_multiplexer_from(
            Some("/tmp/tmux-1000/default,123,0"),
            Some("1234.pts-0.host")
        ),
        TerminalMultiplexer::Tmux
    );
    assert_eq!(
        detect_multiplexer_from(Some(""), Some("1234.pts-0.host")),
        TerminalMultiplexer::Screen
    );
    assert_eq!(
        detect_multiplexer_from(None, Some("1234.pts-0.host")),
        TerminalMultiplexer::Screen
    );
}

#[test]
fn format_osc52_for_handles_plain_tmux_and_screen_passthrough() {
    let cases = [
        (
            "plain",
            "hello",
            TerminalMultiplexer::None,
            "\x1b]52;c;aGVsbG8=\x07",
        ),
        (
            "tmux",
            "hello",
            TerminalMultiplexer::Tmux,
            concat!("\x1bP", "tmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\"),
        ),
        (
            "screen",
            "hello",
            TerminalMultiplexer::Screen,
            "\x1bP\x1b]52;c;aGVsbG8=\x07\x1b\\",
        ),
        ("empty", "", TerminalMultiplexer::None, "\x1b]52;c;\x07"),
    ];

    for (name, input, mux, expected) in cases {
        let seq = format_osc52_for(input, mux);
        assert_eq!(seq, expected, "{name}");
        if mux == TerminalMultiplexer::Tmux {
            assert!(
                !seq.contains("\x1b\x1b\\"),
                "{name}: must use BEL terminator"
            );
        }
    }
}

#[test]
fn copy_to_clipboard_writes_and_summarizes() {
    let mut buf = Vec::new();
    let text = "line 1\nline 2";
    let summary = copy_to_clipboard(&mut buf, text).expect("write to vec");
    assert_eq!(summary.lines, 2);
    assert_eq!(summary.bytes, 13);
    assert!(!summary.exceeds_limit);
    let written = String::from_utf8(buf).expect("valid utf8");
    let expected_encoded = STANDARD.encode(text.as_bytes());
    assert!(written.contains(&format!("]52;c;{expected_encoded}\x07")));
}

#[test]
fn copy_to_clipboard_flags_large_payload() {
    let mut buf = Vec::new();
    let payload = "a".repeat(OSC52_LARGE_PAYLOAD_BYTES + 1);
    let summary = copy_to_clipboard(&mut buf, &payload).expect("write to vec");
    assert_eq!(summary.lines, 1);
    assert_eq!(summary.bytes, OSC52_LARGE_PAYLOAD_BYTES + 1);
    assert!(summary.exceeds_limit);
}

#[test]
fn copy_to_clipboard_handles_empty_input() {
    assert_eq!(
        format_osc52_for("", TerminalMultiplexer::None),
        "\x1b]52;c;\x07"
    );
    let mut buf = Vec::new();
    let summary = copy_to_clipboard(&mut buf, "").expect("write to vec");
    assert_eq!(
        summary,
        CopySummary {
            lines: 0,
            bytes: 0,
            exceeds_limit: false,
        }
    );
    let written = String::from_utf8(buf).expect("valid utf8");
    assert!(written.contains("]52;c;\x07"));
}

#[test]
fn run_cli_stdin_handles_success_failure_and_missing_binary() {
    assert!(run_cli_stdin("cat", &[], b"hello clipboard"));
    assert!(!run_cli_stdin("false", &[], b"hello clipboard"));
    assert!(!run_cli_stdin(
        "ox-nonexistent-clipboard-helper-binary",
        &[],
        b"hello clipboard",
    ));
}

#[test]
fn run_cli_stdin_times_out_and_kills_stalled_child() {
    let payload = vec![b'x'; 256 * 1024];
    let start = Instant::now();
    let ok = run_cli_stdin_with_timeout("sleep", &["5"], &payload, Duration::from_millis(50));

    assert!(!ok);
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn write_unix_clipboard_with_dispatches_wayland_x11_and_wsl_and_falls_back() {
    // Short-circuits on Wayland success without falling back to X11.
    let mut wayland_calls = Vec::new();
    let wayland_env = UnixClipboardEnv::from_parts(Some("wayland-0"), Some(":0"), None, None);
    assert!(write_unix_clipboard_with(
        &wayland_env,
        "wayland text",
        &mut |prog, args, input| {
            wayland_calls.push((
                prog.to_owned(),
                args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
                String::from_utf8_lossy(input).into_owned(),
            ));
            true
        },
    ));
    assert_eq!(
        wayland_calls,
        vec![("wl-copy".into(), vec![], "wayland text".into())]
    );

    // Falls back from failing wl-copy to xclip when DISPLAY is set.
    let mut fallback_calls = Vec::new();
    assert!(write_unix_clipboard_with(
        &wayland_env,
        "copied",
        &mut |prog, args, input| {
            fallback_calls.push((
                prog.to_owned(),
                args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
                String::from_utf8_lossy(input).into_owned(),
            ));
            prog != "wl-copy"
        },
    ));
    assert_eq!(
        fallback_calls,
        vec![
            ("wl-copy".into(), vec![], "copied".into()),
            (
                "xclip".into(),
                vec!["-selection".into(), "clipboard".into()],
                "copied".into(),
            ),
        ]
    );

    // WSL_INTEROP alone triggers clip.exe, and whitespace-only env vars are ignored.
    let mut wsl_calls = Vec::new();
    let wsl_env = UnixClipboardEnv::from_parts(Some("  "), Some(""), None, Some("/run/WSL/1"));
    assert!(write_unix_clipboard_with(
        &wsl_env,
        "wsl text",
        &mut |prog, args, input| {
            wsl_calls.push((
                prog.to_owned(),
                args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
                String::from_utf8_lossy(input).into_owned(),
            ));
            true
        },
    ));
    assert_eq!(
        wsl_calls,
        vec![("clip.exe".into(), vec![], "wsl text".into())]
    );

    // Unset / whitespace-only env vars or all-failing helpers return false.
    let empty_env = UnixClipboardEnv::from_parts(Some(" "), None, Some(""), None);
    assert!(!write_unix_clipboard_with(
        &empty_env,
        "ignored",
        &mut |_, _, _| true,
    ));
    assert!(!write_unix_clipboard_with(
        &wayland_env,
        "fail",
        &mut |_, _, _| false,
    ));
}

#[test]
fn write_wsl_clipboard_with_dispatches_ascii_and_falls_back_to_powershell() {
    let mut ascii_calls = Vec::new();
    let ok = write_wsl_clipboard_with("plain ascii", &mut |prog, args, input| {
        ascii_calls.push((
            prog.to_owned(),
            args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
            input.to_vec(),
        ));
        true
    });

    assert!(ok);
    assert_eq!(
        ascii_calls,
        vec![("clip.exe".into(), vec![], b"plain ascii".to_vec())]
    );

    let mut fallback_calls = Vec::new();
    let ok = write_wsl_clipboard_with("plain ascii", &mut |prog, args, input| {
        fallback_calls.push((
            prog.to_owned(),
            args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
            input.to_vec(),
        ));
        prog != "clip.exe"
    });

    assert!(ok);
    assert_eq!(
        fallback_calls,
        vec![
            ("clip.exe".into(), vec![], b"plain ascii".to_vec()),
            (
                "powershell.exe".into(),
                vec![
                    "-NoProfile".into(),
                    "-NonInteractive".into(),
                    "-Command".into(),
                    WSL_CLIPBOARD_WRITE_SCRIPT.into(),
                ],
                b"plain ascii".to_vec(),
            ),
        ]
    );
}

#[test]
fn write_wsl_clipboard_with_uses_powershell_for_non_ascii_and_never_falls_back_to_clip_exe() {
    let expected_args = vec![
        "-NoProfile".to_owned(),
        "-NonInteractive".to_owned(),
        "-Command".to_owned(),
        WSL_CLIPBOARD_WRITE_SCRIPT.to_owned(),
    ];

    for (label, text) in [
        ("cjk", "只修改之前已合入的记录，"),
        ("emoji", "hello 🚀"),
        ("ascii_with_nul", "a\0b"),
    ] {
        let mut calls = Vec::new();
        let ok = write_wsl_clipboard_with(text, &mut |prog, args, input| {
            calls.push((
                prog.to_owned(),
                args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
                input.to_vec(),
            ));
            true
        });

        assert!(ok, "{label}: powershell.exe write should succeed");
        assert_eq!(
            calls,
            vec![(
                "powershell.exe".into(),
                expected_args.clone(),
                text.as_bytes().to_vec(),
            )],
            "{label}: must skip clip.exe and pass exact UTF-8 bytes to powershell.exe"
        );
    }

    let cjk = "只修改之前已合入的记录，";
    let mut pwsh_calls = Vec::new();
    let ok = write_wsl_clipboard_with(cjk, &mut |prog, args, input| {
        pwsh_calls.push((
            prog.to_owned(),
            args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
            input.to_vec(),
        ));
        prog == "pwsh.exe"
    });

    assert!(ok);
    assert_eq!(
        pwsh_calls,
        vec![
            (
                "powershell.exe".into(),
                expected_args.clone(),
                cjk.as_bytes().to_vec(),
            ),
            (
                "pwsh.exe".into(),
                expected_args.clone(),
                cjk.as_bytes().to_vec(),
            ),
        ]
    );

    let mut all_fail_calls = Vec::new();
    let ok = write_wsl_clipboard_with(cjk, &mut |prog, args, input| {
        all_fail_calls.push((
            prog.to_owned(),
            args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
            input.to_vec(),
        ));
        false
    });

    assert!(!ok);
    assert!(
        all_fail_calls.iter().all(|(prog, _, _)| prog != "clip.exe"),
        "non-ASCII failure must never fall back to clip.exe"
    );
    assert_eq!(
        all_fail_calls,
        vec![
            (
                "powershell.exe".into(),
                expected_args.clone(),
                cjk.as_bytes().to_vec(),
            ),
            ("pwsh.exe".into(), expected_args, cjk.as_bytes().to_vec()),
        ]
    );
}

#[test]
fn read_clipboard_with_dispatches_ssh_and_local() {
    let local = read_clipboard_with(false, || Ok(ClipboardContent::Text("local".into())))
        .expect("local read");
    assert_eq!(local, ClipboardContent::Text("local".into()));

    let ssh_err = read_clipboard_with(true, || Ok(ClipboardContent::Text("unreachable".into())))
        .expect_err("ssh should fail");
    let msg = ssh_err.to_string();
    assert!(msg.contains("SSH"));
    assert!(msg.contains("data:image/...;base64,..."));
}

#[test]
fn decode_clipboard_image_sniffs_valid_images_and_rejects_invalid_magic() {
    let png = b"\x89PNG\r\n\x1a\nclip-bytes".to_vec();
    assert_eq!(
        decode_clipboard_image("image/png", png.clone()).expect("valid png"),
        ClipboardContent::Image {
            media_type: "image/png".into(),
            bytes: png,
        }
    );

    let err = decode_clipboard_image("image/png", b"not-an-image".to_vec())
        .expect_err("invalid magic bytes must fail");
    assert!(err.to_string().contains("unrecognized magic bytes"));
}

#[test]
fn pick_preferred_image_mime_orders_formats_and_ignores_non_images() {
    assert_eq!(
        pick_preferred_image_mime("text/plain\nimage/jpeg\nimage/png\n"),
        Some("image/png")
    );
    assert_eq!(
        pick_preferred_image_mime("text/plain\nimage/gif\nimage/webp\n"),
        Some("image/webp")
    );
    assert_eq!(pick_preferred_image_mime("text/plain\nUTF8_STRING\n"), None);
}

#[test]
fn read_unix_clipboard_reads_wayland_image_and_text() {
    let png = b"\x89PNG\r\n\x1a\nclip-bytes".to_vec();

    let mut wayland_img = |prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        assert_eq!(prog, "wl-paste");
        match args {
            ["--list-types"] => Ok((true, b"text/plain\nimage/png\n".to_vec())),
            ["--no-newline", "--type", "image/png"] => Ok((true, png.clone())),
            _ => Ok((false, Vec::new())),
        }
    };
    assert_eq!(
        read_unix_clipboard_with(Some("wayland-0"), None, None, None, &mut wayland_img)
            .expect("wayland image"),
        ClipboardContent::Image {
            media_type: "image/png".into(),
            bytes: png,
        }
    );

    let mut wayland_txt = |prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        assert_eq!(prog, "wl-paste");
        match args {
            ["--list-types"] => Ok((true, b"text/plain\n".to_vec())),
            ["--no-newline"] => Ok((true, b"hello wayland".to_vec())),
            _ => Ok((false, Vec::new())),
        }
    };
    assert_eq!(
        read_unix_clipboard_with(Some("wayland-0"), None, None, None, &mut wayland_txt)
            .expect("wayland text"),
        ClipboardContent::Text("hello wayland".into())
    );
}

#[test]
fn read_unix_clipboard_errors_on_empty_wayland_clipboard() {
    let mut wayland_empty = |_prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        match args {
            ["--list-types"] => Ok((true, b"text/plain\n".to_vec())),
            _ => Ok((true, Vec::new())),
        }
    };
    assert!(
        read_unix_clipboard_with(Some("wayland-0"), None, None, None, &mut wayland_empty)
            .expect_err("empty wayland")
            .to_string()
            .contains("Wayland clipboard is empty")
    );
}

#[test]
fn read_unix_clipboard_reads_x11_image_and_text() {
    let png = b"\x89PNG\r\n\x1a\nclip-bytes".to_vec();

    let mut x11_img = |prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        assert_eq!(prog, "xclip");
        match args {
            ["-selection", "clipboard", "-t", "TARGETS", "-o"] => {
                Ok((true, b"UTF8_STRING\nimage/png\n".to_vec()))
            }
            ["-selection", "clipboard", "-t", "image/png", "-o"] => Ok((true, png.clone())),
            _ => Ok((false, Vec::new())),
        }
    };
    assert_eq!(
        read_unix_clipboard_with(None, Some(":0"), None, None, &mut x11_img).expect("x11 image"),
        ClipboardContent::Image {
            media_type: "image/png".into(),
            bytes: png,
        }
    );

    let mut x11_txt = |prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        assert_eq!(prog, "xclip");
        match args {
            ["-selection", "clipboard", "-t", "TARGETS", "-o"] => {
                Ok((true, b"UTF8_STRING\n".to_vec()))
            }
            ["-selection", "clipboard", "-o"] => Ok((true, b"hello x11".to_vec())),
            _ => Ok((false, Vec::new())),
        }
    };
    assert_eq!(
        read_unix_clipboard_with(None, Some(":0"), None, None, &mut x11_txt).expect("x11 text"),
        ClipboardContent::Text("hello x11".into())
    );
}

#[test]
fn read_unix_clipboard_errors_on_empty_x11_clipboard() {
    let mut x11_empty = |_prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        match args {
            ["-selection", "clipboard", "-t", "TARGETS", "-o"] => {
                Ok((true, b"UTF8_STRING\n".to_vec()))
            }
            _ => Ok((true, Vec::new())),
        }
    };
    assert!(
        read_unix_clipboard_with(None, Some(":0"), None, None, &mut x11_empty)
            .expect_err("empty x11")
            .to_string()
            .contains("X11 clipboard is empty")
    );
}

#[test]
fn read_unix_clipboard_reads_wsl_powershell_image_and_text() {
    let png = b"\x89PNG\r\n\x1a\nclip-bytes".to_vec();
    let png_b64 = STANDARD.encode(&png);

    let mut wsl_img = |prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        assert_eq!(prog, "powershell.exe");
        if args.last().is_some_and(|cmd| cmd.contains("GetImage")) {
            Ok((true, png_b64.as_bytes().to_vec()))
        } else {
            Ok((false, Vec::new()))
        }
    };
    assert_eq!(
        read_unix_clipboard_with(None, None, Some("Ubuntu"), None, &mut wsl_img)
            .expect("wsl image"),
        ClipboardContent::Image {
            media_type: "image/png".into(),
            bytes: png,
        }
    );

    let mut wsl_txt = |prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        assert_eq!(prog, "powershell.exe");
        if args.last() == Some(&WSL_CLIPBOARD_READ_SCRIPT) {
            Ok((true, "只修改之前已合入的记录， 🚀\n".as_bytes().to_vec()))
        } else {
            Ok((true, Vec::new()))
        }
    };
    assert_eq!(
        read_unix_clipboard_with(None, None, None, Some("/run/WSL/1"), &mut wsl_txt)
            .expect("wsl utf8 text"),
        ClipboardContent::Text("只修改之前已合入的记录， 🚀\n".into())
    );
}

#[test]
fn read_powershell_clipboard_falls_back_from_powershell_exe_to_pwsh_exe() {
    let mut missing_ps_calls = Vec::new();
    let mut missing_ps = |prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        missing_ps_calls.push((
            prog.to_owned(),
            args.last().copied().unwrap_or("").to_owned(),
        ));
        if prog == "powershell.exe" {
            return Err(io::Error::new(io::ErrorKind::NotFound, "not found"));
        }
        if args.last() == Some(&WSL_CLIPBOARD_READ_SCRIPT) {
            Ok((true, "中文剪贴板内容".as_bytes().to_vec()))
        } else {
            Ok((true, Vec::new()))
        }
    };

    let content = read_powershell_clipboard_with(&mut missing_ps)
        .expect("pwsh fallback should succeed")
        .expect("clipboard text");
    assert_eq!(content, ClipboardContent::Text("中文剪贴板内容".into()));
    assert_eq!(
        missing_ps_calls,
        vec![
            (
                "powershell.exe".into(),
                WSL_CLIPBOARD_IMAGE_SCRIPT.to_owned()
            ),
            ("pwsh.exe".into(), WSL_CLIPBOARD_IMAGE_SCRIPT.to_owned()),
            (
                "powershell.exe".into(),
                WSL_CLIPBOARD_READ_SCRIPT.to_owned()
            ),
            ("pwsh.exe".into(), WSL_CLIPBOARD_READ_SCRIPT.to_owned()),
        ]
    );

    let mut failing_ps_calls = Vec::new();
    let mut failing_ps = |prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        failing_ps_calls.push((
            prog.to_owned(),
            args.last().copied().unwrap_or("").to_owned(),
        ));
        if prog == "powershell.exe" {
            return Ok((false, Vec::new()));
        }
        if args.last() == Some(&WSL_CLIPBOARD_READ_SCRIPT) {
            Ok((true, "fallback 🚀".as_bytes().to_vec()))
        } else {
            Ok((true, Vec::new()))
        }
    };

    let content = read_powershell_clipboard_with(&mut failing_ps)
        .expect("pwsh fallback after powershell failure should succeed")
        .expect("clipboard text");
    assert_eq!(content, ClipboardContent::Text("fallback 🚀".into()));
    assert_eq!(
        failing_ps_calls,
        vec![
            (
                "powershell.exe".into(),
                WSL_CLIPBOARD_IMAGE_SCRIPT.to_owned()
            ),
            ("pwsh.exe".into(), WSL_CLIPBOARD_IMAGE_SCRIPT.to_owned()),
            (
                "powershell.exe".into(),
                WSL_CLIPBOARD_READ_SCRIPT.to_owned()
            ),
            ("pwsh.exe".into(), WSL_CLIPBOARD_READ_SCRIPT.to_owned()),
        ]
    );
}

#[test]
fn read_powershell_clipboard_distinguishes_missing_tool_from_errors() {
    let mut missing = |_prog: &str, _args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        Err(io::Error::new(io::ErrorKind::NotFound, "not found"))
    };
    assert_eq!(
        read_powershell_clipboard_with(&mut missing).expect("missing powershell returns Ok(None)"),
        None
    );

    let mut wsl_fail =
        |_prog: &str, _args: &[&str]| -> io::Result<(bool, Vec<u8>)> { Ok((false, Vec::new())) };
    assert!(
        read_powershell_clipboard_with(&mut wsl_fail)
            .expect_err("powershell non-zero")
            .to_string()
            .contains("non-zero")
    );

    let mut wsl_empty =
        |_prog: &str, _args: &[&str]| -> io::Result<(bool, Vec<u8>)> { Ok((true, Vec::new())) };
    let empty_err = read_unix_clipboard_with(None, None, Some("Ubuntu"), None, &mut wsl_empty)
        .expect_err("empty WSL clipboard must propagate error");
    assert!(
        empty_err.to_string().contains("clipboard is empty"),
        "expected empty clipboard error, got: {empty_err}"
    );

    let mut wsl_bad_b64 = |_prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        if args.last().is_some_and(|cmd| cmd.contains("GetImage")) {
            Ok((true, b"!!!not-base64!!!".to_vec()))
        } else {
            Ok((true, Vec::new()))
        }
    };
    let decode_err = read_unix_clipboard_with(None, None, Some("Ubuntu"), None, &mut wsl_bad_b64)
        .expect_err("invalid WSL image base64 must propagate error");
    assert!(
        decode_err.to_string().contains("invalid base64 image"),
        "expected base64 decode error, got: {decode_err}"
    );

    let mut timeout_calls = Vec::new();
    let mut wsl_timeout = |prog: &str, _args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        timeout_calls.push(prog.to_owned());
        Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"))
    };
    let timeout_err = read_powershell_clipboard_with(&mut wsl_timeout)
        .expect_err("non-NotFound I/O error must propagate immediately");
    assert!(
        timeout_err
            .to_string()
            .contains("failed to invoke `powershell.exe`"),
        "expected invoke error, got: {timeout_err}"
    );
    assert_eq!(timeout_calls, vec!["powershell.exe".to_owned()]);

    let mut wsl_invalid_utf8 = |_prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        if args.last() == Some(&WSL_CLIPBOARD_READ_SCRIPT) {
            Ok((true, vec![0xff, 0xfe]))
        } else {
            Ok((true, Vec::new()))
        }
    };
    let utf8_err = read_powershell_clipboard_with(&mut wsl_invalid_utf8)
        .expect_err("invalid UTF-8 bytes must error");
    assert!(
        utf8_err.to_string().contains("not valid UTF-8"),
        "expected UTF-8 error, got: {utf8_err}"
    );
}

#[test]
fn read_unix_clipboard_errors_when_no_clipboard_tool_is_available() {
    let mut missing_tool = |_prog: &str, _args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        Err(io::Error::new(io::ErrorKind::NotFound, "not found"))
    };
    assert!(
        read_unix_clipboard_with(
            Some("wayland-0"),
            Some(":0"),
            Some("Ubuntu"),
            None,
            &mut missing_tool,
        )
        .expect_err("no tools")
        .to_string()
        .contains("no supported clipboard tool")
    );
}

#[test]
fn read_unix_clipboard_distinguishes_empty_clipboard_from_missing_tool() {
    let mut saw_xclip = false;
    let mut wayland_empty_list = |prog: &str, _args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
        if prog == "xclip" {
            saw_xclip = true;
        }
        Ok((false, Vec::new()))
    };
    let wayland_err = read_unix_clipboard_with(
        Some("wayland-0"),
        Some(":0"),
        None,
        None,
        &mut wayland_empty_list,
    )
    .expect_err("empty wayland clipboard must error");
    assert!(
        wayland_err
            .to_string()
            .contains("Wayland clipboard is empty"),
        "installed wl-paste with empty clipboard must not report missing tool: {wayland_err}"
    );
    assert!(
        !saw_xclip,
        "installed wl-paste with empty clipboard must not fall through to xclip"
    );

    let mut x11_empty_targets =
        |_prog: &str, _args: &[&str]| -> io::Result<(bool, Vec<u8>)> { Ok((false, Vec::new())) };
    let x11_err = read_unix_clipboard_with(None, Some(":0"), None, None, &mut x11_empty_targets)
        .expect_err("empty x11 clipboard must error");
    assert!(
        x11_err.to_string().contains("X11 clipboard is empty"),
        "installed xclip with empty clipboard must not report missing tool: {x11_err}"
    );

    let mut x11_text_without_targets =
        |_prog: &str, args: &[&str]| -> io::Result<(bool, Vec<u8>)> {
            match args {
                ["-selection", "clipboard", "-o"] => Ok((true, b"plain text".to_vec())),
                _ => Ok((false, Vec::new())),
            }
        };
    assert_eq!(
        read_unix_clipboard_with(None, Some(":0"), None, None, &mut x11_text_without_targets)
            .expect("x11 plain text fallback"),
        ClipboardContent::Text("plain text".into())
    );
}

#[test]
fn run_cli_capture_captures_stdout_status_and_spawn_errors() {
    assert_eq!(
        run_cli_capture("printf", &["ok"]).expect("printf succeeds"),
        (true, b"ok".to_vec())
    );
    assert_eq!(
        run_cli_capture("false", &[]).expect("false runs"),
        (false, Vec::new())
    );
    assert!(run_cli_capture("ox-nonexistent-clipboard-cli", &[]).is_err());
}

#[test]
fn run_cli_capture_with_timeout_kills_stalled_child() {
    let start = Instant::now();
    let err = run_cli_capture_with_timeout("sleep", &["5"], Duration::from_millis(50))
        .expect_err("stalled child should time out");

    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn macos_read_with_prefers_image_and_falls_back_to_pbpaste() {
    let png_bytes = b"\x89PNG\r\n\x1a\npayload".to_vec();
    let expected_png = png_bytes.clone();
    let image = super::macos::read_with(|prog, args| {
        assert_eq!(prog, "osascript");
        let tmp_path = args.last().expect("temp file arg");
        std::fs::write(tmp_path, &png_bytes)?;
        Ok((true, b"image/png\n".to_vec()))
    })
    .expect("read macos image");
    assert_eq!(
        image,
        ClipboardContent::Image {
            media_type: "image/png".to_owned(),
            bytes: expected_png,
        }
    );

    let text = super::macos::read_with(|prog, _args| match prog {
        "osascript" => Ok((true, Vec::new())),
        "pbpaste" => Ok((true, b"hello macos".to_vec())),
        other => panic!("unexpected program: {other}"),
    })
    .expect("fallback to pbpaste");
    assert_eq!(text, ClipboardContent::Text("hello macos".to_owned()));

    let empty_err = super::macos::read_with(|prog, _args| match prog {
        "osascript" => Ok((false, Vec::new())),
        "pbpaste" => Ok((true, Vec::new())),
        other => panic!("unexpected program: {other}"),
    })
    .expect_err("empty clipboard must error");
    assert!(empty_err.to_string().contains("empty"));

    let fail_err = super::macos::read_with(|prog, _args| match prog {
        "osascript" | "pbpaste" => Ok((false, Vec::new())),
        other => panic!("unexpected program: {other}"),
    })
    .expect_err("pbpaste failure must error");
    assert!(fail_err.to_string().contains("non-zero"));
}
