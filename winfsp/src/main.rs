#[cfg(windows)]
mod fs;
#[cfg(windows)]
mod mount;
#[cfg(windows)]
mod security;

use std::process::ExitCode;

#[cfg(windows)]
fn main() -> ExitCode {
    match mount::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mcpfs-winfsp: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("mcpfs-winfsp: Windows only");
    ExitCode::FAILURE
}
