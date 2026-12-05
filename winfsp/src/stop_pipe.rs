use std::io;
use std::os::windows::io::AsRawHandle;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;

use crate::mount::Shutdown;
use crate::security::{check, for_stop_pipe};

const STOP: u8 = 1;
const ACCEPTED: u8 = 2;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const SERVER_STEP_TIMEOUT: Duration = Duration::from_millis(250);

fn name(pid: u32) -> io::Result<String> {
    let mut session = 0;
    // The session ID is derived from this process, so the endpoint stays session-local.
    unsafe { check(ProcessIdToSessionId(std::process::id(), &mut session))? };
    Ok(format!(r"\\.\pipe\mcpfs-winfsp-stop-{session}-{pid}"))
}

pub fn listen() -> Result<NamedPipeServer> {
    open_server(true)
}

fn open_server(first: bool) -> Result<NamedPipeServer> {
    let mut descriptor = for_stop_pipe()?;
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.as_mut_ptr().cast(),
        bInheritHandle: 0,
    };
    // CreateNamedPipe copies the descriptor while both buffers are live.
    let server = unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .max_instances(2)
            .create_with_security_attributes_raw(
                name(std::process::id())?,
                (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
            )
    }?;
    Ok(server)
}

pub async fn serve(mut server: NamedPipeServer, shutdown: &'static Shutdown) -> Result<()> {
    loop {
        if let Err(error) = server.connect().await {
            if !disconnected(&error) {
                return Err(error.into());
            }
            server = open_server(false)?;
            continue;
        }
        // A peer that opens the endpoint and sends nothing must give way before
        // a real unmount client's overall retry deadline expires.
        if matches!(
            tokio::time::timeout(SERVER_STEP_TIMEOUT, server.read_u8()).await,
            Ok(Ok(STOP))
        ) && matches!(
            tokio::time::timeout(SERVER_STEP_TIMEOUT, server.write_u8(ACCEPTED)).await,
            Ok(Ok(()))
        ) {
            // The client closes its end after reading the reply. Give it a
            // bounded chance to receive it even if discovery can stop at once.
            let _ = tokio::time::timeout(Duration::from_millis(100), server.read_u8()).await;
            shutdown.request();
            // Preserve the endpoint while this instance is stopping.
            std::future::pending::<()>().await;
        }
        // A fresh instance discards overlapped completions from the previous peer.
        // Create it before dropping the old handle so the endpoint remains present.
        server = open_server(false)?;
    }
}

fn disconnected(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::UnexpectedEof
        || error.raw_os_error().is_some_and(|code| {
            matches!(
                code as u32,
                ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED
            )
        })
}

pub async fn unmount(pid: u32) -> Result<()> {
    let pipe = name(pid)?;
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        loop {
            match exchange(pid, &pipe).await {
                Err(error)
                    if error.downcast_ref::<io::Error>().is_some_and(|io| {
                        disconnected(io) || io.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    }) =>
                {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                result => return result,
            }
        }
    })
    .await
    .context("waiting for unmount acknowledgement")?
}

async fn exchange(pid: u32, pipe: &str) -> Result<()> {
    let mut client = ClientOptions::new()
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(pipe)
        .with_context(|| format!("PID {pid} has no accessible mcpfs-winfsp stop pipe"))?;
    let mut actual_pid = 0;
    // Verify the identity of this open pipe before sending a stop request.
    unsafe {
        check(GetNamedPipeServerProcessId(
            client.as_raw_handle(),
            &mut actual_pid,
        ))?;
    }
    ensure!(actual_pid == pid, "stop pipe does not belong to PID {pid}");
    client.write_u8(STOP).await?;
    let reply = client.read_u8().await?;
    ensure!(reply == ACCEPTED, "invalid response from PID {pid}");
    Ok(())
}
