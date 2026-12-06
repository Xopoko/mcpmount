// Modified in mcpmount, a project based on openai/mcpfs.
#[cfg(target_os = "linux")]
mod fs;

use std::process::ExitCode;

#[cfg(target_os = "linux")]
use {
    anyhow::{Context, Result, ensure},
    fuser::MountOption,
    mcpfs_vfs::{MountOptions, Vfs, parse_mount},
    std::ffi::OsString,
    tokio::runtime::Runtime,
};

#[cfg(target_os = "linux")]
const USAGE: &str = "\
mcpfs-fusefs mount [--policy-command PROGRAM] [--request-timeout SECONDS] SERVER_URI MOUNTPOINT [--resource URI]... [--bearer-token-command PROGRAM] [-- PROGRAM ARG...]
mcpfs-fusefs mount [--policy-command PROGRAM] [--request-timeout SECONDS] MOUNTPOINT --server NAME URI [--resource URI]... [--bearer-token-env VAR | --bearer-token-command PROGRAM] [--request-timeout SECONDS] [--command PROGRAM ARG...] [--server NAME URI ...]...

--policy-command reads each tool call as JSON on stdin. Exit status 0 allows it.
In a named mount, --command consumes arguments up to the next --server.";

#[cfg(target_os = "linux")]
fn mount(args: &[OsString]) -> Result<bool> {
    let (mountpoint, servers, request_timeout) = parse_mount(args)?;
    ensure!(
        mountpoint.is_dir(),
        "mountpoint must be an existing directory"
    );
    let rt = Runtime::new()?;
    let helper = std::env::current_exe()?;
    let mut options = MountOptions::posix(helper);
    options.request_timeout = request_timeout;
    let (vfs, sessions) = rt.block_on(Vfs::connect(servers, options, None))?;
    let fs = fs::Mount::new(vfs, rt.handle().clone());
    let mounted = fuser::mount2(
        fs,
        mountpoint,
        &[
            MountOption::FSName("mcpfs".into()),
            MountOption::RO,
            MountOption::DefaultPermissions,
            MountOption::NoDev,
            MountOption::NoSuid,
            MountOption::Exec,
        ],
    );
    let stopped = rt.block_on(sessions.shutdown());
    mounted.context("mounting FUSE filesystem")?;
    stopped?;
    Ok(true)
}

#[cfg(target_os = "linux")]
fn run() -> Result<bool> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let help = |flag: &OsString| flag == "--help" || flag == "-h";
    match args.as_slice() {
        [flag] if help(flag) => {
            println!("{USAGE}");
            Ok(true)
        }
        [op, flag] if op == "mount" && help(flag) => {
            println!("{USAGE}");
            Ok(true)
        }
        [op, rest @ ..] if op == "mount" => mount(rest),
        _ => mcpfs::run_helper(&args),
    }
}

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    use std::io::Write;

    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            // As a tool helper, stderr may share a pipe with stdout that the reader has closed.
            let _ = writeln!(std::io::stderr().lock(), "mcpfs-fusefs: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("mcpfs-fusefs: Linux only");
    ExitCode::FAILURE
}
