// Modified in mcpmount, a project based on openai/mcpfs.
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match mcpfs::run_helper(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("mcpfs: {error:#}");
            ExitCode::FAILURE
        }
    }
}
