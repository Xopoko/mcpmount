// Modified in mcpmount, a project based on openai/mcpfs.
#[cfg(windows)]
mod diagnostics;
#[cfg(windows)]
mod fs;
#[cfg(windows)]
mod mount;
#[cfg(windows)]
mod reparse;
#[cfg(windows)]
mod security;
#[cfg(windows)]
mod stop_pipe;

use std::process::ExitCode;

#[cfg(windows)]
fn main() -> ExitCode {
    if diagnostics::install().is_err() {
        return ExitCode::FAILURE;
    }
    match mount::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            diagnostics::report_at_exit(format_args!("mcpmount: {error:#}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "macos")]
fn main() -> ExitCode {
    match mcpmount::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            mcpmount::report_at_exit(format_args!("mcpmount: {error:#}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn main() -> ExitCode {
    eprintln!("mcpmount: this release mounts on Windows and macOS; on Linux use mcpfs-fusefs");
    ExitCode::FAILURE
}
