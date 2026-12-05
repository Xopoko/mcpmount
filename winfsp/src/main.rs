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
    use std::io::Write;
    match mount::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(std::io::stderr().lock(), "mcpfs-winfsp: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("mcpfs-winfsp: Windows only");
    ExitCode::FAILURE
}
