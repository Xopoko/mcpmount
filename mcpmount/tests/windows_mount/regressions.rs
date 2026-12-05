use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};

use mcpfs_ioctl::windows::{APPEND, RUN, WAIT};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    CreateEventW, OpenProcess, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};

use super::*;

#[path = "../../src/reparse.rs"]
mod reparse;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py")
}

#[test]
#[ignore = "requires a WinFsp installation"]
fn failed_resource_open_and_shutdown_ignore_stderr_backpressure() -> Result<()> {
    shim()?;
    for flood_pipe in [false, true] {
        let work = tempfile::tempdir()?;
        let root = work.path().join("mount");
        let log = work.path().join("mount.log");
        let flooded = work.path().join("flooded");
        let mut launch = command(ADAPTER);
        launch
            .args(["mount", "stdio://"])
            .arg(&root)
            .args(["--", "py", "-3.11", "-X", "utf8"])
            .arg(fixture())
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        if flood_pipe {
            launch
                .arg("--flood-stderr")
                .arg(&flooded)
                .stderr(Stdio::piped());
        } else {
            launch.stderr(File::create(&log)?);
        }
        let mut mount = RunningMount {
            child: launch.spawn()?,
            log,
        };
        mount.wait_ready(&root)?;
        if flood_pipe {
            eventually(Duration::from_secs(3), || Ok(flooded.exists()))?;
            thread::sleep(Duration::from_millis(100));
        }
        let unreadable = root.join("resources/foo/a/unreadable");
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let reader = thread::spawn(move || {
            let _ = send.send(File::open(unreadable));
        });
        let failure = receive
            .recv_timeout(Duration::from_secs(2))
            .with_context(|| format!("resource open blocked with flood_pipe={flood_pipe}"))?;
        assert!(failure.is_err());
        reader.join().unwrap();
        if !flood_pipe {
            eventually(Duration::from_secs(2), || {
                Ok(mount.diagnostic().contains("-32601"))
            })?;
        }
        let started = Instant::now();
        mount.stop()?;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!root.exists());
    }
    Ok(())
}

struct FixtureProcess(OwnedHandle);

impl Drop for FixtureProcess {
    fn drop(&mut self) {
        if unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) } == WAIT_TIMEOUT {
            // This is the test fixture's retained process handle, even if its PID is recycled.
            unsafe {
                TerminateProcess(self.0.as_raw_handle(), 1);
                WaitForSingleObject(self.0.as_raw_handle(), 2000);
            }
        }
    }
}

#[test]
#[ignore = "requires a WinFsp installation"]
fn shutdown_terminates_stalled_stdio_process_trees() -> Result<()> {
    shim()?;
    let work = tempfile::tempdir()?;
    let launcher = work.path().join("launcher.cmd");
    fs::write(&launcher, b"@echo off\r\npy -3.11 %*\r\n")?;
    let python = command("py")
        .args(["-3.11", "-c", "import sys; print(sys.executable)"])
        .output()?;
    let python = PathBuf::from(stdout(&python)?.trim());
    for (program, version) in [
        (launcher.as_path(), &[][..]),
        (python.as_path(), &[][..]),
        (Path::new("py"), &["-3.11"][..]),
    ] {
        let session = tempfile::tempdir_in(work.path())?;
        let root = session.path().join("mount");
        let pidfile = session.path().join("pid");
        let log = session.path().join("mount.log");
        let child = command(ADAPTER)
            .args(["mount", "--request-timeout", "30", "stdio://"])
            .arg(&root)
            .arg("--")
            .arg(program)
            .args(version)
            .args(["-X", "utf8"])
            .arg(fixture())
            .arg("--stall-on-call")
            .arg(&pidfile)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log)?)
            .spawn()?;
        let mut mount = RunningMount { child, log };
        mount.wait_ready(&root)?;
        let held = open_tool(&root)?;
        start_call(&held, b"{}")?;
        let mut pid = None;
        eventually(Duration::from_secs(3), || {
            pid = fs::read_to_string(&pidfile)
                .ok()
                .and_then(|value| value.parse::<u32>().ok());
            Ok(pid.is_some())
        })?;
        let process = unsafe { OpenProcess(SYNCHRONIZE | PROCESS_TERMINATE, 0, pid.unwrap()) };
        ensure!(
            !process.is_null(),
            "opening the test fixture process: {}",
            io::Error::last_os_error()
        );
        let process = FixtureProcess(unsafe { OwnedHandle::from_raw_handle(process) });
        let tool = open_tool(&root)?;
        let input = format!("{{\"value\":\"{}\"}}", "x".repeat(128 * 1024));
        start_call(&tool, input.as_bytes())?;
        thread::sleep(Duration::from_millis(150));

        let started = Instant::now();
        mount
            .stop()
            .with_context(|| format!("stopping {program:?}"))?;
        assert!(started.elapsed() < Duration::from_secs(6), "{program:?}");
        assert_eq!(
            unsafe { WaitForSingleObject(process.0.as_raw_handle(), 1000) },
            WAIT_OBJECT_0,
            "{program:?}"
        );
        assert!(!root.exists());
    }
    Ok(())
}

fn open_tool(root: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_OVERLAPPED)
        .open(root.join("tools/do_stuff.exe"))
}

#[derive(Default)]
struct PendingIo {
    input: Vec<u8>,
    output: [u8; 4],
    overlapped: OVERLAPPED,
}

impl PendingIo {
    fn start(
        file: &File,
        code: u32,
        input: Vec<u8>,
        output_size: u32,
    ) -> io::Result<(Box<Self>, OwnedHandle, bool)> {
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        let mut pending = Box::new(Self {
            input,
            ..Self::default()
        });
        pending.overlapped.hEvent = event.as_raw_handle();
        // The request and its buffers stay in the same allocation through completion.
        let status = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                code,
                pending.input.as_ptr().cast(),
                pending.input.len() as u32,
                pending.output.as_mut_ptr().cast(),
                output_size,
                null_mut(),
                &mut pending.overlapped,
            )
        };
        let waiting = status == 0;
        if waiting {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(error);
            }
        }
        Ok((pending, event, waiting))
    }
}

fn start_call(file: &File, input: &[u8]) -> io::Result<()> {
    let send = |code, input, output_size| {
        let (pending, _event, waiting) = PendingIo::start(file, code, input, output_size)?;
        let mut written = 0;
        if waiting
            && unsafe {
                GetOverlappedResult(
                    file.as_raw_handle(),
                    &raw const pending.overlapped,
                    &mut written,
                    1,
                )
            } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    for chunk in input.chunks(4092) {
        let mut frame = vec![0; 4096];
        frame[..4].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
        frame[4..4 + chunk.len()].copy_from_slice(chunk);
        send(APPEND, frame, 0)?;
    }
    send(RUN, Vec::new(), 4)
}

#[test]
#[ignore = "requires a WinFsp installation"]
fn closing_last_tool_handle_notifies_the_server_before_unmount() -> Result<()> {
    shim()?;
    for waiting in [false, true] {
        let work = tempfile::tempdir()?;
        let root = work.path().join("mount");
        let mut mount = RunningMount::start(&root, work.path(), Some("30"), &fixture())?;
        let tool = open_tool(&root)?;
        start_call(&tool, b"{}")?;
        eventually(Duration::from_secs(3), || {
            Ok(work.path().join("started").exists())
        })?;
        let wait = if waiting {
            let (io, event, pending) =
                PendingIo::start(&tool, WAIT, 250u32.to_le_bytes().to_vec(), 4)?;
            assert!(pending);
            thread::sleep(Duration::from_millis(20));
            let active = unsafe { WaitForSingleObject(event.as_raw_handle(), 0) } == WAIT_TIMEOUT;
            Some((io, event, active))
        } else {
            None
        };
        drop(tool);
        if let Some((io, event, active)) = wait {
            if unsafe { WaitForSingleObject(event.as_raw_handle(), 2000) } != WAIT_OBJECT_0 {
                // Retain buffers until the process exits if the OS still owns the request.
                std::mem::forget((io, event));
                bail!("closed WAIT did not complete");
            }
            assert!(active, "WAIT was already complete at close");
        }
        let log = work.path().join("requests.log");
        eventually(Duration::from_secs(2), || {
            Ok(fs::read_to_string(&log)?
                .lines()
                .any(|line| line == "notifications/cancelled"))
        })?;
        assert!(root.join("search.exe").is_file());
        mount.stop()?;
    }
    Ok(())
}

fn stop_pipe(pid: u32) -> String {
    let mut session = 0;
    assert_ne!(
        unsafe { ProcessIdToSessionId(std::process::id(), &mut session) },
        0
    );
    format!(r"\\.\pipe\mcpmount-stop-{session}-{pid}")
}

#[test]
#[ignore = "checks Windows named pipe reconnects"]
fn unmount_retries_a_disconnected_pipe() -> Result<()> {
    shim()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let pid = std::process::id();
        let pipe = stop_pipe(pid);
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(2)
            .create(&pipe)?;
        let mut client = tokio::process::Command::from(command(ADAPTER));
        client
            .args(["unmount", &pid.to_string()])
            .kill_on_drop(true);
        let exchange = async {
            server
                .connect()
                .await
                .context("mock initial pipe connection")?;
            assert_eq!(
                server.read_u8().await.context("mock reading first stop")?,
                1
            );
            let replacement = ServerOptions::new().max_instances(2).create(pipe)?;
            drop(server);
            let mut server = replacement;
            server
                .connect()
                .await
                .context("mock replacement pipe connection")?;
            assert_eq!(
                server
                    .read_u8()
                    .await
                    .context("mock reading retried stop")?,
                1
            );
            server
                .write_u8(2)
                .await
                .context("mock writing acknowledgement")?;
            assert!(server.read_u8().await.is_err());
            Ok::<_, anyhow::Error>(())
        };
        let (result, exchange) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(client.output(), exchange)
        })
        .await?;
        let output = result?;
        exchange.with_context(|| {
            format!(
                "mock unmount stderr: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        })?;
        stdout(&output).context("mock unmount client did not recover")?;
        Ok::<_, anyhow::Error>(())
    })?;

    let work = tempfile::tempdir()?;
    let root = work.path().join("mount");
    let mut mount = RunningMount::start(&root, work.path(), None, &fixture())?;
    let pipe = stop_pipe(mount.child.id());
    runtime
        .block_on(async {
            drop(ClientOptions::new().open(pipe)?);
            Ok::<_, io::Error>(())
        })
        .context("abandoning real stop pipe connection")?;
    mount.stop().with_context(|| {
        format!(
            "stopping after abandoned real connection: {}",
            mount.diagnostic()
        )
    })?;
    assert!(!root.exists());
    Ok(())
}

#[test]
fn shim_reparse_data_preserves_the_unc_display_path() -> Result<()> {
    let decode = |buffer: &[u8]| {
        let len = |offset| u16::from_le_bytes([buffer[offset], buffer[offset + 1]]) as usize;
        let name = |offset, bytes| {
            let start = 20 + offset;
            let units: Vec<_> = buffer[start..start + bytes]
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            String::from_utf16(&units).unwrap()
        };
        (name(len(8), len(10)), name(len(12), len(14)))
    };
    for unc in [
        r"\\?\UNC\server\share\mcpfs.exe",
        r"\\server\share\mcpfs.exe",
    ] {
        let (substitute, print) = decode(&reparse::encode_shim_link(Path::new(unc))?);
        assert_eq!(substitute, r"\??\UNC\server\share\mcpfs.exe");
        assert_eq!(print, r"\\server\share\mcpfs.exe");
    }
    let (_, local) = decode(&reparse::shim_link(&fixture())?);
    assert!(local.ends_with(r"tests\mcp_server.py"));
    Ok(())
}
