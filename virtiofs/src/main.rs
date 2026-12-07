// Modified in mcpmount, a project based on openai/mcpfs.
#[cfg(target_os = "linux")]
mod fs;
#[cfg(target_os = "linux")]
mod transport;

use std::process::ExitCode;

#[cfg(target_os = "linux")]
use {
    anyhow::{Context, Result, ensure},
    mcpfs_vfs::{MountOptions, OpenLimits, Vfs, parse_mount},
    signal_hook_registry::SigId,
    std::ffi::OsString,
    std::fs::{remove_file, symlink_metadata},
    std::io,
    std::os::fd::AsRawFd,
    std::os::unix::fs::{FileTypeExt, MetadataExt},
    std::os::unix::net::{UnixListener, UnixStream},
    std::path::{Path, PathBuf},
    std::thread,
    tokio::io::AsyncReadExt,
    tokio::runtime::Runtime,
    tokio::sync::oneshot,
    vhost::vhost_user::Listener,
};

#[cfg(target_os = "linux")]
const USAGE: &str = "Usage:
  mcpfs-virtiofs --guest-helper PATH [--uid UID] [--gid GID] [--policy-command PROGRAM] [--policy-timeout SECONDS] [--request-timeout SECONDS] URL SOCKET [options] [tool filters]
  mcpfs-virtiofs --guest-helper PATH [--uid UID] [--gid GID] [--policy-command PROGRAM] [--policy-timeout SECONDS] [--request-timeout SECONDS] SOCKET --server NAME URL [--request-timeout SECONDS] [options] [tool filters] ...

Use the existing mcpfs mount options with a Unix socket path in place of the
mountpoint. PATH is the absolute path to the mcpfs helper inside the guest.
For each HTTP server, --bearer-token-command PROGRAM supplies a refreshable bearer token.
--policy-command reads each tool call as JSON on stdin. Exit status 0 allows it.
--policy-timeout SECONDS sets its time limit, up to 300 seconds (default 5).
Tool filters per server: [--allow-tool PATTERN]... [--deny-tool PATTERN]... [--read-only-tools]
Put filters before -- for single-server stdio or before --command for named stdio.
UID and GID default to the daemon's effective user and group IDs.";

#[cfg(target_os = "linux")]
const OPEN_LIMITS: OpenLimits = OpenLimits {
    handles: 1024,
    snapshot_bytes: 64 * 1024 * 1024,
};

#[cfg(target_os = "linux")]
struct Socket {
    path: PathBuf,
    device: u64,
    inode: u64,
}

#[cfg(target_os = "linux")]
impl Socket {
    fn bind(path: &Path) -> Result<(Self, Listener)> {
        // SAFETY: only the main thread exists during bind. The private mode is
        // applied atomically at creation and the original mask is immediately restored.
        let listener = unsafe {
            let previous = libc::umask(0o177);
            let listener = UnixListener::bind(path);
            libc::umask(previous);
            listener
        }
        .with_context(|| format!("binding vhost-user socket {}", path.display()))?;
        let metadata = symlink_metadata(path)?;
        ensure!(
            metadata.file_type().is_socket(),
            "vhost-user socket path changed"
        );
        Ok((
            Self {
                path: path.into(),
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            Listener::from(listener),
        ))
    }
}

#[cfg(target_os = "linux")]
impl Drop for Socket {
    fn drop(&mut self) {
        if let Ok(metadata) = symlink_metadata(&self.path)
            && metadata.file_type().is_socket()
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
        {
            let _ = remove_file(&self.path);
        }
    }
}

#[cfg(target_os = "linux")]
struct ShutdownSignals(Vec<SigId>);

#[cfg(target_os = "linux")]
impl ShutdownSignals {
    fn register() -> io::Result<(Self, UnixStream)> {
        let (receiver, sender) = UnixStream::pair()?;
        receiver.set_nonblocking(true)?;
        let mut handlers = Self(Vec::new());
        for signal in [libc::SIGINT, libc::SIGTERM] {
            let sender = sender.try_clone()?;
            let code = [128 + signal as u8];
            // SAFETY: the callback owns the socket and only calls async-signal-safe send.
            // Nonblocking sends cannot wait. A full socket already has a wakeup queued.
            handlers.0.push(unsafe {
                signal_hook_registry::register(signal, move || {
                    libc::send(
                        sender.as_raw_fd(),
                        code.as_ptr().cast(),
                        code.len(),
                        libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                    );
                })
            }?);
        }
        Ok((handlers, receiver))
    }
}

#[cfg(target_os = "linux")]
impl Drop for ShutdownSignals {
    fn drop(&mut self) {
        for id in self.0.drain(..) {
            signal_hook_registry::unregister(id);
        }
    }
}

#[cfg(target_os = "linux")]
fn run(args: &[OsString]) -> Result<ExitCode> {
    if matches!(args, [arg] if arg == "--help" || arg == "-h") {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    let [flag, helper, rest @ ..] = args else {
        anyhow::bail!("{USAGE}");
    };
    ensure!(flag == "--guest-helper", "{USAGE}");
    let helper = Path::new(helper);
    ensure!(
        helper.is_absolute(),
        "--guest-helper requires an absolute guest path"
    );

    // SAFETY: these getters take no arguments and always succeed.
    let (mut uid, mut gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let mut mount_args = rest;
    while let [flag, args @ ..] = mount_args {
        let id = match flag.to_str() {
            Some("--uid") => &mut uid,
            Some("--gid") => &mut gid,
            _ => break,
        };
        let invalid_id = || format!("{} requires a numeric ID", flag.to_string_lossy());
        let (value, rest) = args.split_first().with_context(invalid_id)?;
        *id = value
            .to_str()
            .and_then(|value| value.parse().ok())
            .with_context(invalid_id)?;
        mount_args = rest;
    }
    let (socket, servers, request_timeout) = parse_mount(mount_args)?;
    let mut options = MountOptions::posix(helper);
    options.request_timeout = request_timeout;
    let (_signals, shutdown) = ShutdownSignals::register()?;
    let (socket, mut listener) = Socket::bind(socket)?;

    let runtime = Runtime::new()?;
    runtime.block_on(async {
        let mut shutdown = tokio::net::UnixStream::from_std(shutdown)?;
        let shutdown = async {
            Ok(ExitCode::from(
                shutdown
                    .read_u8()
                    .await
                    .context("reading shutdown signal")?,
            ))
        };
        tokio::pin!(shutdown);
        let (vfs, sessions) = tokio::select! {
            biased;
            signal = &mut shutdown => return signal,
            result = Vfs::connect(servers, options, Some(OPEN_LIMITS)) => result?,
        };
        let fs = fs::GuestFs::new(vfs, runtime.handle().clone(), uid, gid);
        let serve = async move {
            let (send, receive) = oneshot::channel();
            // The vhost API blocks in accept/wait. On a signal, the process exit
            // closes the listener and connection after the main task cleans up.
            thread::Builder::new()
                .name("mcpfs-vhost".into())
                .spawn(move || {
                    let result = transport::serve(fs, &mut listener);
                    drop(listener);
                    let _ = send.send(result);
                })?;
            receive.await.context("vhost-user thread exited")?
        };
        let result = tokio::select! {
            biased;
            signal = &mut shutdown => signal,
            result = serve => result.map(|()| ExitCode::SUCCESS),
        };
        // Release the name even while closing the MCP sessions or a guest is still connected.
        drop(socket);
        let stopped = sessions.shutdown().await;
        result.and_then(|status| stopped.map(|()| status))
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn missing_guest_id_value_identifies_the_option() {
        for flag in ["--uid", "--gid"] {
            let args = ["--guest-helper", "/usr/bin/mcpfs", flag].map(OsString::from);
            assert_eq!(
                run(&args).unwrap_err().to_string(),
                format!("{flag} requires a numeric ID")
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    match run(&std::env::args_os().skip(1).collect::<Vec<_>>()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("mcpfs-virtiofs: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("mcpfs-virtiofs: Linux only");
    ExitCode::FAILURE
}
