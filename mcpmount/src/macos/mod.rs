mod calls;
mod ids;
mod nfs;
mod system;

use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, OnceLock, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use mcpfs_vfs::{MountOptions, OpenLimits, Vfs, parse_mount};
use nfs3_server::stream::NfsStreamServer;
use tokio::net::UnixListener;
use tokio::sync::{Notify, oneshot, watch};
use tokio::task::JoinSet;

use self::nfs::{Adapter, NfsAdapter};
use self::system::{MountSource, Mountpoint, RuntimeDir, Signals};

const USAGE: &str = "\
mcpmount mount [--policy-command PROGRAM] [--policy-timeout SECONDS] [--request-timeout SECONDS] URI MOUNTPOINT [--resource URI]... [--bearer-token-command PROGRAM] [TOOL FILTERS]
mcpmount mount [--policy-command PROGRAM] [--policy-timeout SECONDS] stdio:// MOUNTPOINT [OPTIONS] [TOOL FILTERS] -- PROGRAM [ARGS...]
mcpmount mount [--policy-command PROGRAM] [--policy-timeout SECONDS] [--request-timeout SECONDS] MOUNTPOINT --server NAME URI [--resource URI]... [--bearer-token-env VAR | --bearer-token-command PROGRAM] [--request-timeout SECONDS] [TOOL FILTERS] [--server NAME URI ...]...
mcpmount mount [--policy-command PROGRAM] [--policy-timeout SECONDS] MOUNTPOINT --server NAME stdio:// [OPTIONS] [TOOL FILTERS] --command PROGRAM [ARGS...]
mcpmount unmount PID

MOUNTPOINT is an empty directory owned by the current user or a new directory inside an existing directory.
The mount runs in the foreground. Press Ctrl+C, use unmount PID, or run umount MOUNTPOINT to stop it.
--request-timeout SECONDS sets the resource and tool request timeout (default 5 seconds).
Within a named server's options it overrides the mount default for that server.
--policy-command reads each tool call as JSON on stdin. Exit status 0 allows it.
--policy-timeout SECONDS sets its time limit, up to 300 seconds (default 5).
Tool filters per server: [--allow-tool PATTERN]... [--deny-tool PATTERN]... [--read-only-tools]
In a named mount, --command consumes arguments up to the next --server.";

pub fn run() -> Result<()> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let help = |flag: &OsString| flag == "--help" || flag == "-h";
    if matches!(args.as_slice(), [flag] if help(flag))
        || matches!(args.as_slice(), [op, flag] if op == "mount" && help(flag))
    {
        writeln!(io::stdout().lock(), "{USAGE}")?;
        return Ok(());
    }
    if matches!(args.as_slice(), [op, flag] if op == "unmount" && help(flag)) {
        writeln!(io::stdout().lock(), "mcpmount unmount PID")?;
        return Ok(());
    }

    mcpfs_vfs::set_diagnostic_sink(report);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        match args.as_slice() {
            [op, pid] if op == "unmount" => {
                let pid = pid
                    .to_str()
                    .and_then(|pid| pid.parse().ok())
                    .context("invalid mount process ID")?;
                system::unmount_pid(pid).await
            }
            [op, rest @ ..] if op == "mount" => mount(rest).await,
            _ => bail!("{USAGE}"),
        }
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|requested| *requested).await;
}

async fn mount(args: &[OsString]) -> Result<()> {
    let (path, servers, request_timeout) = parse_mount(args)?;
    let mut signals = Signals::install().context("installing signal handlers")?;
    let helper = std::env::current_exe()?
        .canonicalize()?
        .with_file_name("mcpfs");
    let metadata = helper
        .metadata()
        .with_context(|| format!("locating {}", helper.display()))?;
    ensure!(
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        "{} is not executable",
        helper.display()
    );
    let point = Mountpoint::prepare(path)?;
    let runtime_dir = RuntimeDir::create()?;
    let control = runtime_dir
        .bind_control()
        .context("binding the control socket")?;
    let nfs = runtime_dir.bind_nfs().context("binding the NFS socket")?;
    let source = MountSource::new(&runtime_dir.nfs_path())?;
    let mut options = MountOptions::posix(helper);
    options.request_timeout = request_timeout;
    let limits = OpenLimits {
        handles: 8192,
        snapshot_bytes: 256 * 1024 * 1024,
    };

    let (request_stop, mut stop) = watch::channel(false);
    let (control_result, mut control_outcome) = oneshot::channel();
    let force_stop = Arc::new(Notify::new());
    let force = force_stop.clone();
    let watcher = tokio::spawn(async move {
        let result = tokio::select! {
            _ = signals.wait() => Ok(()),
            result = system::receive_stop(&control) => result.context("receiving a stop request"),
        };
        let _ = control_result.send(result);
        request_stop.send_replace(true);
        signals.wait().await;
        force.notify_one();
    });
    let outcome = async {
        let Some((vfs, sessions)) =
            Vfs::connect_cancellable(servers, options, Some(limits), stopped(&mut stop)).await?
        else {
            return Ok(());
        };
        let result = match Adapter::new(vfs) {
            Ok(fs) => serve(&point, &source, nfs, Arc::new(fs), &mut stop, &force_stop).await,
            Err(error) => Err(anyhow::anyhow!("building the NFS catalog: {error:?}")),
        };
        result.and(sessions.shutdown().await)
    }
    .await;

    watcher.abort();
    let watcher_outcome = watcher.await;
    if let Err(error) = watcher_outcome
        && !error.is_cancelled()
    {
        return outcome.and(Err(error).context("stop listener"));
    }
    outcome.and(control_outcome.try_recv().unwrap_or(Ok(())))
}

async fn serve(
    point: &Mountpoint,
    source: &MountSource,
    listener: UnixListener,
    fs: Arc<Adapter>,
    stop: &mut watch::Receiver<bool>,
    force_stop: &Notify,
) -> Result<()> {
    let mut server = tokio::spawn(serve_nfs(listener, fs.clone()));
    let mut mounted = None;
    let mut confirmed_gone = false;
    let mut listener_exited = false;
    let result = async {
        if !point
            .mount(source, stop)
            .await
            .with_context(|| format!("mounting {}", point.path().display()))?
        {
            return Ok(());
        }
        let entry = mounted.insert(
            source
                .mounted(point)?
                .context("NFS mount did not appear in the mount table")?,
        );
        point.verify_mounted_at(entry.path())?;
        let message = format!(
            "Mounted {} (PID {})",
            entry.path().display(),
            std::process::id()
        );
        report(format_args!("{message}"));
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        let active = async {
            let mut reported = false;
            loop {
                tick.tick().await;
                match entry.present() {
                    Ok(false) => {
                        confirmed_gone = true;
                        return Ok(());
                    }
                    Err(error) if !reported => {
                        report(format_args!("reading the mount table: {error}; will retry"));
                        reported = true;
                    }
                    Ok(true) | Err(_) => {}
                }
                fs.expire();
            }
        };
        tokio::select! {
            biased;
            _ = stopped(stop) => Ok(()),
            result = active => result,
            result = &mut server => {
                listener_exited = true;
                result.context("NFS listener task").and_then(|result| result.context("serving NFS"))
            }
        }
    }
    .await;
    fs.shutdown();
    // Recover the exact source even if the mount helper was interrupted
    // after the kernel mounted the filesystem.
    let cleanup = async {
        if confirmed_gone {
            return Ok(());
        }
        let mut last_error = None;
        loop {
            let attempt = async {
                if last_error.is_some() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                if mounted.is_none() {
                    mounted = source.mounted(point)?;
                }
                match &mut mounted {
                    Some(entry) => entry.unmount().await,
                    None => Ok(()),
                }
            };
            let error = tokio::select! {
                biased;
                // A second signal stops retries, but never the first attempt.
                _ = force_stop.notified(), if last_error.is_some() => {
                    return Err(last_error.unwrap());
                }
                result = attempt => match result {
                    Ok(()) => return Ok(()),
                    Err(error) => error,
                }
            };
            if last_error.is_none() {
                if listener_exited {
                    report(format_args!("{error:#}; mcpmount will retry unmounting"));
                } else {
                    report(format_args!(
                        "{error:#}; the NFS server keeps running and mcpmount will retry unmounting"
                    ));
                }
            }
            last_error = Some(error);
        }
    }
    .await;
    if !listener_exited {
        server.abort();
        let _ = server.await;
    }
    if let (Err(error), Err(unmount)) = (&result, &cleanup) {
        bail!("{error:#}\nunmount failed: {unmount:#}");
    }
    result.and(cleanup)
}

async fn serve_nfs(listener: UnixListener, fs: Arc<Adapter>) -> io::Result<()> {
    const CONNECTIONS: usize = 32;
    let server = Arc::new(NfsStreamServer::read_only(NfsAdapter(fs)));
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            _ = clients.join_next(), if !clients.is_empty() => {}
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                if clients.len() < CONNECTIONS {
                    let server = server.clone();
                    clients.spawn(async move { let _ = server.serve(stream).await; });
                }
            }
        }
    }
}

pub fn report_at_exit(message: std::fmt::Arguments<'_>) {
    let message = message.to_string();
    let (written, done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = writeln!(io::stderr().lock(), "{message}");
        let _ = written.send(());
    });
    let _ = done.recv_timeout(Duration::from_millis(100));
}

fn report(message: std::fmt::Arguments<'_>) {
    static QUEUE: OnceLock<mpsc::SyncSender<String>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (sender, receiver) = mpsc::sync_channel::<String>(32);
        std::thread::spawn(move || {
            while let Ok(message) = receiver.recv() {
                let _ = writeln!(io::stderr().lock(), "{message}");
            }
        });
        sender
    });
    let _ = queue.try_send(message.to_string());
}
