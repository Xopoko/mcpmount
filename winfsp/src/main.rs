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

#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("mcpmount: this release mounts only on Windows; on Linux use mcpfs-fusefs");
    ExitCode::FAILURE
}
