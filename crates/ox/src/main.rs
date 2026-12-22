//! CLI entry point for `oxide-code`.

use std::process::ExitCode;

fn main() -> ExitCode {
    if let Some(code) = ox::try_run_sandbox_exec() {
        return code;
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("Error: failed to initialize async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(ox::run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err:#}");
            ExitCode::FAILURE
        }
    }
}
