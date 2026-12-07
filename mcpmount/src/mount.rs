use std::ffi::OsString;
use std::io::{self, Write};
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::null;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use mcpfs_vfs::{MountOptions, OpenLimits, Vfs, parse_mount};
use tokio::runtime::Runtime;
use tokio::sync::watch;
use windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LoadLibraryExW,
};
use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows::core::{HSTRING, PCWSTR, w};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForSingleObject,
};
use winfsp::host::FileSystemHost;

use crate::diagnostics;
use crate::fs::{Controls, DISPATCHER_THREADS, Mount, volume_params};
use crate::security::{check, for_current_user, owned_handle};
use crate::stop_pipe;

const USAGE: &str = "\
mcpmount mount [--policy-command PROGRAM] [--policy-timeout SECONDS] [--request-timeout SECONDS] SERVER_URI MOUNTPOINT [--resource URI]... [--bearer-token-command PROGRAM] [TOOL FILTERS] [-- PROGRAM ARG...]
mcpmount mount [--policy-command PROGRAM] [--policy-timeout SECONDS] [--request-timeout SECONDS] MOUNTPOINT --server NAME URI [--resource URI]... [--bearer-token-env VAR | --bearer-token-command PROGRAM] [--request-timeout SECONDS] [TOOL FILTERS] [--command PROGRAM ARG...] [--server NAME URI ...]...
mcpmount unmount PID

MOUNTPOINT is a drive letter (M:) or a new directory inside an existing directory.
The mount runs in the foreground. Press Ctrl+C or use unmount PID to stop it.
--policy-command reads each tool call as JSON on stdin. Exit status 0 allows it.
--policy-timeout SECONDS sets its time limit, up to 300 seconds (default 5).
Tool filters per server: [--allow-tool PATTERN]... [--deny-tool PATTERN]... [--read-only-tools]
In a named mount, --command consumes arguments up to the next --server.";

static SHUTDOWN: OnceLock<Shutdown> = OnceLock::new();

pub struct Shutdown {
    requested: OwnedHandle,
    complete: OwnedHandle,
}

impl Shutdown {
    fn install() -> Result<&'static Self> {
        // Manual-reset events bridge native console and WinFsp callbacks.
        let (requested, complete) = unsafe {
            let requested = owned_handle(CreateEventW(null(), 1, 0, null()))?;
            let complete = owned_handle(CreateEventW(null(), 1, 0, null()))?;
            (requested, complete)
        };
        let signal = SHUTDOWN.get_or_init(|| Self {
            requested,
            complete,
        });
        // Windows keeps the console handler until process exit, as it does the static events.
        unsafe { check(SetConsoleCtrlHandler(Some(console_handler), 1))? };
        Ok(signal)
    }

    pub fn request(&self) {
        // The event remains valid for the lifetime of the process.
        unsafe { SetEvent(self.requested.as_raw_handle()) };
    }

    fn is_requested(&self) -> bool {
        // A zero wait lets startup honor an unmount request before publishing the volume.
        unsafe { WaitForSingleObject(self.requested.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }

    async fn wait_during_startup(&self) {
        while !self.is_requested() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn wait(&self) -> io::Result<()> {
        // The event remains valid for the lifetime of the process.
        if unsafe { WaitForSingleObject(self.requested.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn finish(&self) {
        // A console-close handler may be waiting for us to finish cleaning up.
        unsafe { SetEvent(self.complete.as_raw_handle()) };
    }
}

unsafe extern "system" fn console_handler(event: u32) -> windows_sys::core::BOOL {
    let Some(shutdown) = SHUTDOWN.get() else {
        return 0;
    };
    match event {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => shutdown.request(),
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => {
            shutdown.request();
            // Windows can terminate the process once this handler returns.
            unsafe { WaitForSingleObject(shutdown.complete.as_raw_handle(), 4_000) };
        }
        _ => return 0,
    }
    1
}

fn mountpoint(path: &Path) -> Result<PathBuf> {
    if let Some(text) = path.to_str() {
        let drive = text.trim_end_matches(['\\', '/']);
        if let [letter, b':'] = drive.as_bytes()
            && letter.is_ascii_alphabetic()
        {
            return Ok(PathBuf::from(drive.to_ascii_uppercase()));
        }
    }
    let path = std::path::absolute(path).context("resolving the mountpoint")?;
    match path.symlink_metadata() {
        Ok(_) => bail!("mountpoint already exists: {}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("checking the mountpoint"),
    }
    ensure!(
        path.parent().is_some_and(Path::is_dir),
        "mountpoint's parent must be an existing directory: {}",
        path.display()
    );
    Ok(path)
}

fn init_winfsp() -> Result<()> {
    // The Rust bindings use their bundled headers and import library. The DLL comes
    // from the runtime installation, which does not need to be on PATH.
    fn install_dir(key: PCWSTR) -> Option<PathBuf> {
        let mut path = [0u16; 260];
        let mut len = size_of_val(&path) as u32;
        // The registry API writes at most len bytes into the stack buffer.
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key,
                w!("InstallDir"),
                RRF_RT_REG_SZ,
                None,
                Some(path.as_mut_ptr().cast()),
                Some(&mut len),
            )
        };
        status.ok().ok()?;
        let path = winfsp::U16CStr::from_slice(&path[..len as usize / 2]).ok()?;
        Some(PathBuf::from(path.to_os_string()))
    }

    let install = install_dir(w!("SOFTWARE\\WOW6432Node\\WinFsp"))
        .or_else(|| install_dir(w!("SOFTWARE\\WinFsp")))
        .context("WinFsp installation not found; install the WinFsp 2.x runtime")?;
    let dll = match std::env::consts::ARCH {
        "x86_64" => "winfsp-x64.dll",
        "x86" => "winfsp-x86.dll",
        "aarch64" => "winfsp-a64.dll",
        arch => bail!("unsupported WinFsp architecture: {arch}"),
    };
    let dll = install.join("bin").join(dll);
    let name = HSTRING::from(dll.as_os_str());
    // Keep this module loaded for the life of the process for MSVC delay imports.
    unsafe {
        LoadLibraryExW(
            &name,
            None,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
    }
    .with_context(|| format!("loading {}", dll.display()))?;
    winfsp::winfsp_init().context("initializing WinFsp")?;
    Ok(())
}

fn mount(args: &[OsString]) -> Result<()> {
    let (path, servers, request_timeout) = parse_mount(args)?;
    let path = mountpoint(path)?;
    let shim = std::env::current_exe()?.with_file_name("mcpfs.exe");
    let image = std::fs::read(&shim).with_context(|| {
        format!(
            "reading the tool shim next to the adapter: {}",
            shim.display()
        )
    })?;
    let link = crate::reparse::shim_link(&shim).context("resolving the installed tool shim")?;
    let mut options = MountOptions::windows(image.into());
    options.request_timeout = request_timeout;
    init_winfsp()?;
    let security = for_current_user()?;
    let runtime = Runtime::new()?;
    let shutdown = Shutdown::install().context("registering shutdown handlers")?;
    let result = (|| {
        let pipe = runtime
            .block_on(async { stop_pipe::listen() })
            .context("opening the unmount pipe")?;
        let listener = runtime.spawn(async move {
            if let Err(error) = stop_pipe::serve(pipe, shutdown).await {
                diagnostics::report(format_args!("mcpmount: stop pipe: {error}"));
                shutdown.request();
            }
        });
        let limits = OpenLimits {
            handles: 8192,
            snapshot_bytes: 256 * 1024 * 1024,
        };
        let Some((vfs, sessions)) = runtime.block_on(Vfs::connect_cancellable(
            servers,
            options,
            Some(limits),
            shutdown.wait_during_startup(),
        ))?
        else {
            return Ok(());
        };
        let mounted = (|| {
            if shutdown.is_requested() {
                return Ok(());
            }
            let (closing, open_state) = watch::channel(false);
            let controls = Arc::new(Controls::default());
            let fs = Mount::new(
                vfs,
                runtime.handle().clone(),
                security,
                open_state,
                shutdown,
                controls.clone(),
                link,
            );
            let mut host = FileSystemHost::<Mount>::new(volume_params(), fs)
                .context("creating the WinFsp volume")?;
            host.mount(&path)
                .with_context(|| format!("mounting {}", path.display()))?;
            host.start_with_threads(DISPATCHER_THREADS)
                .context("starting the WinFsp dispatcher")?;
            let (failed, readiness_error) = std::sync::mpsc::sync_channel(1);
            diagnostics::report_result(
                format_args!(
                    "mcpmount: mounted {} (PID {})",
                    path.display(),
                    std::process::id()
                ),
                move |result| {
                    if let Err(error) = result {
                        let _ = failed.try_send(error);
                        shutdown.request();
                    }
                },
            );
            let stopped = shutdown.wait().context("waiting for unmount");
            closing.send_replace(true);
            controls.drain(Duration::from_secs(1));
            host.stop();
            host.unmount();
            match readiness_error.try_recv() {
                Ok(error) => Err(error).context("writing mount readiness"),
                Err(_) => stopped,
            }
        })();
        let closed = runtime.block_on(sessions.shutdown());
        listener.abort();
        mounted.and(closed)
    })();
    shutdown.finish();
    result
}

pub fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [command, rest @ ..] if command == "mount" => {
            if matches!(rest, [flag] if flag == "--help" || flag == "-h") {
                writeln!(io::stdout().lock(), "{USAGE}")?;
                Ok(())
            } else {
                mount(rest)
            }
        }
        [command, flag]
            if command == "unmount" && matches!(flag.to_str(), Some("--help" | "-h")) =>
        {
            writeln!(io::stdout().lock(), "mcpmount unmount PID")?;
            Ok(())
        }
        [command, pid] if command == "unmount" => {
            let pid = pid
                .to_str()
                .context("expected a process ID")?
                .parse()
                .context("invalid process ID")?;
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(stop_pipe::unmount(pid))
        }
        [flag] if flag == "--help" || flag == "-h" => {
            writeln!(io::stdout().lock(), "{USAGE}")?;
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}
