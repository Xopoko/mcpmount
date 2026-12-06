// Modified in mcpmount, a project based on openai/mcpfs.
use std::process::ExitCode;

#[cfg(any(windows, test))]
mod shim;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> ExitCode {
    use std::io::Write;

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match mcpfs::run_helper(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            // stderr may share a pipe with stdout that the reader has closed.
            let _ = writeln!(std::io::stderr().lock(), "mcpfs: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn main() -> ExitCode {
    use std::io::Write;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        GetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
    };

    // Keep an unattended invocation from presenting hard-error or WER dialogs.
    unsafe { SetErrorMode(GetErrorMode() | SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match shim::run(&args) {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(std::io::stderr().lock(), "mcpfs: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn main() -> ExitCode {
    eprintln!("mcpfs: supported on Linux, macOS and Windows");
    ExitCode::FAILURE
}
