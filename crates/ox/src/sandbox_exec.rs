//! Early synchronous `--sandbox-exec` trampoline executed before Tokio runtime initialization.

use std::ffi::{OsStr, OsString};
use std::process::ExitCode;

/// Checks whether the process was invoked as `ox --sandbox-exec --spec-fd <N> -- <program> [args]`
/// and, if so, applies the OS sandbox synchronously before replacing the process image.
///
/// Returns `None` for normal CLI invocations so `main` can start the async runtime.
pub fn try_run_sandbox_exec() -> Option<ExitCode> {
    let args: Vec<OsString> = std::env::args_os().collect();
    if args.get(1).map(OsString::as_os_str) != Some(OsStr::new("--sandbox-exec")) {
        return None;
    }

    let (spec_fd, program, program_args) = match parse_sandbox_exec_args(&args[2..]) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("Error: {msg}");
            return Some(ExitCode::FAILURE);
        }
    };

    match ox_sys::sandbox::exec_from_spec_fd(spec_fd, &program, &program_args) {
        Ok(never) => match never {},
        Err(err) => {
            eprintln!("Error: sandbox exec failed: {err}");
            Some(ExitCode::FAILURE)
        }
    }
}

fn parse_sandbox_exec_args(args: &[OsString]) -> Result<(u32, String, Vec<String>), String> {
    let mut spec_fd: Option<u32> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let current = args[idx].as_os_str();
        if current == OsStr::new("--") {
            idx += 1;
            break;
        }
        if current == OsStr::new("--spec-fd") {
            let Some(raw_fd) = args.get(idx + 1).and_then(|v| v.to_str()) else {
                return Err("missing numeric value after --spec-fd".to_owned());
            };
            let fd = raw_fd
                .parse::<u32>()
                .map_err(|_| format!("invalid --spec-fd value `{raw_fd}`"))?;
            spec_fd = Some(fd);
            idx += 2;
            continue;
        }
        return Err(format!(
            "unexpected argument `{}` before `--` in --sandbox-exec",
            current.to_string_lossy()
        ));
    }

    let spec_fd = spec_fd.ok_or_else(|| "missing required --spec-fd <N> flag".to_owned())?;
    let Some(program_os) = args.get(idx) else {
        return Err("missing target program after `--` in --sandbox-exec".to_owned());
    };
    let program = program_os
        .to_str()
        .ok_or_else(|| "target program path is not valid UTF-8".to_owned())?
        .to_owned();

    let mut program_args = Vec::with_capacity(args.len().saturating_sub(idx + 1));
    for arg in &args[idx + 1..] {
        let text = arg
            .to_str()
            .ok_or_else(|| "target program argument is not valid UTF-8".to_owned())?;
        program_args.push(text.to_owned());
    }

    Ok((spec_fd, program, program_args))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::parse_sandbox_exec_args;

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn parse_sandbox_exec_args_accepts_valid_invocation() {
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
            (
                0,
                "/bin/sh".to_owned(),
                vec!["-c".to_owned(), "echo ok".to_owned()]
            )
        );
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
}
