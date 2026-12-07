// Modified in mcpmount, a project based on openai/mcpfs.
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use mcpfs_vfs::{FsError, Vfs};

use crate::protocol::*;

fn protocol_errno(error: ProtocolError) -> i32 {
    match error {
        ProtocolError::InvalidFrame => libc::EINVAL,
        ProtocolError::BudgetExceeded => libc::ENOSPC,
        ProtocolError::InputTooLarge => libc::E2BIG,
        ProtocolError::AlreadyRun => libc::EALREADY,
        ProtocolError::NotReady => libc::EAGAIN,
    }
}

pub const APPEND: u32 = nix::request_code_write!(b'M', 0x70, FRAME) as u32;
pub const RUN: u32 = nix::request_code_none!(b'M', 0x71) as u32;
pub const NEXT: u32 = nix::request_code_read!(b'M', 0x72, FRAME) as u32;
pub fn errno(error: FsError) -> i32 {
    match error {
        FsError::NotFound => libc::ENOENT,
        FsError::NotDirectory => libc::ENOTDIR,
        FsError::IsDirectory => libc::EISDIR,
        FsError::BadHandle => libc::EBADF,
        FsError::TooManyOpenFiles => libc::EMFILE,
        FsError::SnapshotBudget => libc::ENOSPC,
        FsError::NoAttribute => libc::ENODATA,
        FsError::NotTool => libc::ENOTTY,
        FsError::Io => libc::EIO,
    }
}

pub fn listxattr(vfs: &Vfs, ino: u64) -> Result<Vec<u8>, i32> {
    let names = vfs.listxattr(ino).map_err(errno)?;
    Ok(names
        .into_iter()
        .flat_map(|name| name.bytes().chain([0]))
        .collect())
}

/// Linux's restricted ioctl framing is shared by the local and guest adapters.
#[derive(Default)]
pub struct Ioctls {
    calls: Mutex<HashMap<u64, Arc<Mutex<Call>>>>,
    budget: ByteBudget,
}

pub enum Prepared {
    Reply(Vec<u8>),
    Run(Run),
}

pub struct Run {
    ino: u64,
    fh: u64,
    input: BufferedInput,
    state: Arc<Mutex<Call>>,
    budget: ByteBudget,
}

impl Ioctls {
    pub fn with_byte_limit(limit: usize) -> Self {
        Self {
            calls: Mutex::default(),
            budget: ByteBudget::with_byte_limit(limit),
        }
    }

    pub fn clear(&self, vfs: &Vfs) {
        let mut calls = self.calls.lock().unwrap();
        vfs.clear_handles();
        calls.clear();
    }

    pub fn release(&self, vfs: &Vfs, ino: u64, fh: u64) {
        if vfs.release(ino, fh) {
            let call = self.calls.lock().unwrap().remove(&fh);
            drop(call);
        }
    }

    /// Prepare RUN synchronously so a later APPEND cannot race argument decoding.
    pub fn prepare(
        &self,
        vfs: &Vfs,
        ino: u64,
        fh: u64,
        cmd: u32,
        input: &[u8],
        output: u32,
    ) -> Result<Prepared, i32> {
        let state = {
            let mut calls = self.calls.lock().unwrap();
            vfs.validate_tool(ino, fh).map_err(errno)?;
            calls
                .entry(fh)
                .or_insert_with(|| Arc::new(Mutex::new(Call::Input(BufferedInput::default()))))
                .clone()
        };
        let mut call = state.lock().unwrap();
        match cmd {
            APPEND if input.len() == FRAME && output == 0 => {
                call.append(input, &self.budget).map_err(protocol_errno)?;
                Ok(Prepared::Reply(Vec::new()))
            }
            RUN if input.is_empty() && output == 0 => {
                let input = call.begin().map_err(protocol_errno)?;
                drop(call);
                Ok(Prepared::Run(Run {
                    ino,
                    fh,
                    input,
                    state,
                    budget: self.budget.clone(),
                }))
            }
            NEXT if input.is_empty() && output as usize == FRAME => {
                Ok(Prepared::Reply(call.next().map_err(protocol_errno)?))
            }
            _ => Err(libc::ENOTTY),
        }
    }
}

impl Run {
    pub async fn execute(self, vfs: &Vfs) -> Result<i32, i32> {
        let Self {
            ino,
            fh,
            input,
            state,
            budget,
        } = self;
        let parsed = tokio::task::spawn_blocking(move || {
            serde_json::from_slice(input.as_slice()).map_err(|_| input)
        });
        let arguments = match parsed.await {
            Ok(Ok(arguments)) => arguments,
            Ok(Err(input)) => {
                *state.lock().unwrap() = Call::Input(input);
                return Err(libc::EINVAL);
            }
            Err(error) => {
                *state.lock().unwrap() = Call::Input(BufferedInput::default());
                eprintln!("mcpfs: decoding tool arguments: {error}");
                return Err(libc::EIO);
            }
        };
        let result = vfs.invoke(ino, fh, arguments).await.map_err(errno)?;
        state
            .lock()
            .unwrap()
            .finish(result.bytes, &budget)
            .map_err(protocol_errno)?;
        Ok(status_code(result.status))
    }
}

fn ioctl(file: &File, cmd: u32, frame: Option<&mut [u8; FRAME]>) -> io::Result<i32> {
    let ptr = frame.map_or(std::ptr::null_mut(), |b| b.as_mut_ptr());
    // SAFETY: cmd describes either no argument or exactly FRAME initialized bytes. The buffer
    // lives through the syscall and the kernel copies it across the restricted FUSE ioctl ABI.
    let result = unsafe { libc::ioctl(file.as_raw_fd(), cmd as _, ptr) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}

/// Send one JSON object over the script's own fd and read the complete result and status.
fn invoke(path: &Path, input: &[u8]) -> Result<(Vec<u8>, i32)> {
    let file = File::open(path).context("opening mounted tool")?;
    for chunk in input.chunks(PAYLOAD) {
        ioctl(&file, APPEND, Some(&mut frame(chunk))).context("appending ioctl arguments")?;
    }
    let status = ioctl(&file, RUN, None).context("invoking mounted tool")?;
    let mut bytes = Vec::new();
    loop {
        let mut buf = [0; FRAME];
        ioctl(&file, NEXT, Some(&mut buf)).context("reading ioctl result")?;
        let chunk =
            payload(&buf).map_err(|error| io::Error::from_raw_os_error(protocol_errno(error)))?;
        if chunk.is_empty() {
            break;
        }
        bytes.extend_from_slice(chunk);
    }
    Ok((bytes, status))
}

pub fn invoke_cli(file: &Path, args: &[OsString]) -> Result<bool> {
    let (pretty, args) = match args {
        [flag, args @ ..] if flag == "--pretty" => (true, args),
        _ => (false, args),
    };
    let (bytes, status) = invoke(file, &mcpfs_vfs::tool_input(args)?)?;
    write_result(
        &bytes,
        pretty,
        status,
        io::stdout().lock(),
        io::stderr().lock(),
    )
}
