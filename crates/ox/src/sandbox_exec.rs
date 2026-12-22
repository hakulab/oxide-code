//! Early synchronous `--sandbox-exec` trampoline executed before Tokio runtime initialization.

use std::ffi::{OsStr, OsString};
use std::process::ExitCode;

use ox_sys::sandbox::{SANDBOX_EXEC_FLAG, SPEC_FD_FLAG, exec_from_spec_fd};

/// Checks whether the process was invoked as `ox --sandbox-exec --spec-fd <N> -- <program> [args]`
/// and, if so, applies the OS sandbox synchronously before replacing the process image.
///
/// Returns `None` for normal CLI invocations so `main` can start the async runtime.
pub fn try_run_sandbox_exec() -> Option<ExitCode> {
    let args: Vec<OsString> = std::env::args_os().collect();
    if args.get(1).map(OsString::as_os_str) != Some(OsStr::new(SANDBOX_EXEC_FLAG)) {
        return None;
    }

    let (spec_fd, program, program_args) = match parse_sandbox_exec_args(&args[2..]) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("Error: {msg}");
            return Some(ExitCode::FAILURE);
        }
    };

    match exec_from_spec_fd(spec_fd, &program, &program_args) {
        Ok(never) => match never {},
        Err(err) => {
            eprintln!("Error: sandbox exec failed: {err}");
            Some(ExitCode::FAILURE)
        }
    }
}

fn parse_sandbox_exec_args(args: &[OsString]) -> Result<(u32, OsString, Vec<OsString>), String> {
    let mut spec_fd: Option<u32> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let current = args[idx].as_os_str();
        if current == OsStr::new("--") {
            idx += 1;
            break;
        }
        if current == OsStr::new(SPEC_FD_FLAG) {
            let Some(raw_fd) = args.get(idx + 1).and_then(|v| v.to_str()) else {
                return Err(format!("missing numeric value after {SPEC_FD_FLAG}"));
            };
            let fd = raw_fd
                .parse::<u32>()
                .map_err(|_| format!("invalid {SPEC_FD_FLAG} value `{raw_fd}`"))?;
            spec_fd = Some(fd);
            idx += 2;
            continue;
        }
        return Err(format!(
            "unexpected argument `{}` before `--` in {SANDBOX_EXEC_FLAG}",
            current.to_string_lossy()
        ));
    }

    let spec_fd = spec_fd.ok_or_else(|| format!("missing required {SPEC_FD_FLAG} <N> flag"))?;
    let Some(program) = args.get(idx) else {
        return Err(format!(
            "missing target program after `--` in {SANDBOX_EXEC_FLAG}"
        ));
    };

    let program_args = args[idx + 1..].to_vec();
    Ok((spec_fd, program.clone(), program_args))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt as _;

    use super::parse_sandbox_exec_args;

    #[test]
    fn parse_sandbox_exec_args_accepts_valid_invocation_and_non_utf8_bytes() {
        let parsed = parse_sandbox_exec_args(&os_args(&[
            "--spec-fd",
            "0",
            "--",
            "/bin/sh",
            "-c",
            "echo ok",
        ]))
        .expect("parse valid args");
        assert_eq!(
            parsed,
            (0, OsString::from("/bin/sh"), os_args(&["-c", "echo ok"]))
        );

        let non_utf8 = OsString::from_vec(vec![b'f', 0xff, b'o']);
        let raw_args = vec![
            OsString::from("--spec-fd"),
            OsString::from("0"),
            OsString::from("--"),
            OsString::from("/bin/echo"),
            non_utf8.clone(),
        ];
        let (_, program, program_args) =
            parse_sandbox_exec_args(&raw_args).expect("preserve non-UTF-8 arg");
        assert_eq!(program, OsString::from("/bin/echo"));
        assert_eq!(program_args, vec![non_utf8]);
    }

    #[test]
    fn parse_sandbox_exec_args_rejects_missing_or_invalid_inputs() {
        assert!(parse_sandbox_exec_args(&os_args(&["--", "/bin/true"])).is_err());
        assert!(
            parse_sandbox_exec_args(&os_args(&["--spec-fd", "abc", "--", "/bin/true"])).is_err()
        );
        assert!(parse_sandbox_exec_args(&os_args(&["--spec-fd", "0", "--"])).is_err());
        assert!(parse_sandbox_exec_args(&os_args(&["--unknown", "--spec-fd", "0"])).is_err());
    }

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }
}
