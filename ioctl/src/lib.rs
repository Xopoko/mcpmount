// Modified in mcpmount, a project based on openai/mcpfs.
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use mcpfs_vfs::{FsError, MAX_TOOL_INPUT, ToolStatus, Vfs};
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub const FRAME: usize = 4096;
const HEADER: usize = 4;
const PAYLOAD: usize = FRAME - HEADER;
pub const APPEND: u32 = nix::request_code_write!(b'M', 0x70, FRAME) as u32;
pub const RUN: u32 = nix::request_code_none!(b'M', 0x71) as u32;
pub const NEXT: u32 = nix::request_code_read!(b'M', 0x72, FRAME) as u32;
// A zero RUN result comes from a daemon that does not report tool status.
pub const RUN_SUCCEEDED: i32 = 1;
pub const RUN_FAILED: i32 = 2;
// NEXT still returns compact JSON. Decode the string before printing it.
pub const RUN_TEXT: i32 = 3;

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

fn fill_frame(frame: &mut [u8], data: &[u8]) {
    frame[..HEADER].copy_from_slice(&(data.len() as u32).to_le_bytes());
    frame[HEADER..HEADER + data.len()].copy_from_slice(data);
}

fn frame(data: &[u8]) -> [u8; FRAME] {
    let mut frame = [0; FRAME];
    fill_frame(&mut frame, data);
    frame
}

fn payload(frame: &[u8]) -> Result<&[u8], i32> {
    let header = frame.get(..HEADER).ok_or(libc::EINVAL)?;
    let len = u32::from_le_bytes(header.try_into().unwrap()) as usize;
    frame[HEADER..].get(..len).ok_or(libc::EINVAL)
}

#[derive(Clone, Debug, Default)]
struct ByteBudget(Option<Arc<Semaphore>>);

impl ByteBudget {
    fn reserve(&self, bytes: usize) -> Result<Option<OwnedSemaphorePermit>, i32> {
        self.0
            .as_ref()
            .map(|budget| {
                budget
                    .clone()
                    .try_acquire_many_owned(bytes.try_into().map_err(|_| libc::ENOSPC)?)
                    .map_err(|_| libc::ENOSPC)
            })
            .transpose()
    }
}

#[derive(Debug, Default)]
struct BufferedInput {
    bytes: Box<[u8]>,
    len: usize,
    permit: Option<OwnedSemaphorePermit>,
}

impl BufferedInput {
    fn append(&mut self, bytes: &[u8], budget: &ByteBudget) -> Result<(), i32> {
        let end = self.len + bytes.len();
        if end > MAX_TOOL_INPUT {
            return Err(libc::E2BIG);
        }
        if end > self.bytes.len() {
            let capacity = end.max(self.bytes.len() * 2).min(MAX_TOOL_INPUT);
            // Account for both buffers while copying into the larger allocation.
            let permit = budget.reserve(capacity)?;
            let mut buffer = vec![0; capacity].into_boxed_slice();
            buffer[..self.len].copy_from_slice(self.as_slice());
            self.bytes = buffer;
            self.permit = permit;
        }
        self.bytes[self.len..end].copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// State belongs to a single open file description. Only RUN may dispatch a remote call.
#[derive(Debug)]
enum Call {
    Input(BufferedInput),
    Running,
    Output {
        bytes: Vec<u8>,
        offset: usize,
        _permit: Option<OwnedSemaphorePermit>,
    },
    Done,
}

impl Call {
    fn append(&mut self, data: &[u8], budget: &ByteBudget) -> Result<(), i32> {
        let Self::Input(input) = self else {
            return Err(libc::EALREADY);
        };
        input.append(payload(data)?, budget)
    }

    fn begin(&mut self) -> Result<BufferedInput, i32> {
        let Self::Input(input) = self else {
            return Err(libc::EALREADY);
        };
        let bytes = std::mem::take(input);
        *self = Self::Running;
        Ok(bytes)
    }

    fn finish(&mut self, bytes: Vec<u8>, budget: &ByteBudget) -> Result<(), i32> {
        // The remote call has already run, even if there is no room for its output.
        *self = Self::Done;
        let permit = budget.reserve(bytes.capacity())?;
        *self = Self::Output {
            bytes,
            offset: 0,
            _permit: permit,
        };
        Ok(())
    }

    fn next(&mut self) -> Result<Vec<u8>, i32> {
        let (bytes, offset) = match self {
            Self::Output { bytes, offset, .. } => (bytes, offset),
            Self::Done => return Ok(vec![0; FRAME]),
            _ => return Err(libc::EAGAIN),
        };
        let end = (*offset + PAYLOAD).min(bytes.len());
        let mut result = vec![0; FRAME];
        fill_frame(&mut result, &bytes[*offset..end]);
        if end == bytes.len() {
            *self = Self::Done;
        } else {
            *offset = end;
        }
        Ok(result)
    }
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
            budget: ByteBudget(Some(Arc::new(Semaphore::new(limit)))),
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
                call.append(input, &self.budget)?;
                Ok(Prepared::Reply(Vec::new()))
            }
            RUN if input.is_empty() && output == 0 => {
                let input = call.begin()?;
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
                Ok(Prepared::Reply(call.next()?))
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
        state.lock().unwrap().finish(result.bytes, &budget)?;
        Ok(match result.status {
            ToolStatus::Json => RUN_SUCCEEDED,
            ToolStatus::Error => RUN_FAILED,
            ToolStatus::Text => RUN_TEXT,
        })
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
        let chunk = payload(&buf).map_err(io::Error::from_raw_os_error)?;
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
    write_result(&bytes, pretty, status, io::stdout().lock())
}

fn write_result(bytes: &[u8], pretty: bool, status: i32, mut out: impl Write) -> Result<bool> {
    if status == RUN_TEXT {
        let text: String = serde_json::from_slice(bytes).context("invalid text tool result")?;
        out.write_all(text.as_bytes())?;
        return Ok(true);
    }
    let success = match status {
        RUN_SUCCEEDED => Some(true),
        RUN_FAILED => Some(false),
        _ => None,
    };
    if let (false, Some(success)) = (pretty, success) {
        // A daemon that reports status has already serialized compact JSON.
        out.write_all(bytes)?;
        out.write_all(b"\n")?;
        return Ok(success);
    }
    let result: Value = serde_json::from_slice(bytes).context("invalid tool result")?;
    if success.is_none() {
        ensure!(result.is_object(), "expected a result object");
    }
    if pretty {
        serde_json::to_writer_pretty(&mut out, &result)?;
    } else {
        serde_json::to_writer(&mut out, &result)?;
    }
    out.write_all(b"\n")?;
    Ok(success.unwrap_or_else(|| result["isError"] != true && result.get("error").is_none()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_and_pretty_json_preserve_newlines_inside_strings() {
        let input = br#"["one\ntwo\r\n","literal\\n"]"#;
        let cases: &[(bool, &[u8])] = &[
            (false, b"[\"one\\ntwo\\r\\n\",\"literal\\\\n\"]\n"),
            (true, b"[\n  \"one\\ntwo\\r\\n\",\n  \"literal\\\\n\"\n]\n"),
        ];
        for &(pretty, expected) in cases {
            let mut output = Vec::new();
            assert!(write_result(input, pretty, RUN_SUCCEEDED, &mut output).unwrap());
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn compact_daemon_output_preserves_bytes_and_status() {
        let input = br#"{"resultType":"complete","content":[],"isError":true}"#;
        let mut output = Vec::new();
        assert!(!write_result(input, false, RUN_FAILED, &mut output).unwrap());
        assert_eq!(output.strip_suffix(b"\n"), Some(input.as_slice()));
    }

    #[test]
    fn frame_state_machine() {
        let budget = ByteBudget::default();
        let mut call = Call::Input(BufferedInput::default());
        assert!(matches!(call.next(), Err(libc::EAGAIN)));
        assert!(call.append(&[0xff; FRAME], &budget).is_err());
        call.append(&frame(b"{"), &budget).unwrap();
        call.append(&frame(b"}"), &budget).unwrap();
        assert_eq!(call.begin().unwrap().as_slice(), b"{}");
        assert!(matches!(call.begin(), Err(libc::EALREADY)));
        assert_eq!(call.append(&frame(b"x"), &budget), Err(libc::EALREADY));
        let expected = vec![0xab; FRAME * 3];
        call.finish(expected.clone(), &budget).unwrap();
        let mut bytes = Vec::new();
        loop {
            let buf = call.next().unwrap();
            let chunk = payload(&buf).unwrap();
            if chunk.is_empty() {
                break;
            }
            bytes.extend_from_slice(chunk);
        }
        assert_eq!(bytes, expected);
    }

    #[test]
    fn buffered_inputs_share_the_budget_across_handles_and_running_calls() {
        let budget = Ioctls::with_byte_limit(12).budget;
        let mut first = Call::Input(BufferedInput::default());
        let mut second = Call::Input(BufferedInput::default());
        first.append(&frame(b"one "), &budget).unwrap();
        second.append(&frame(b"other"), &budget).unwrap();
        assert_eq!(first.append(&frame(b"two"), &budget), Err(libc::ENOSPC));

        let running_input = second.begin().unwrap();
        drop(second);
        assert_eq!(first.append(&frame(b"two"), &budget), Err(libc::ENOSPC));
        drop(running_input);
        first.append(&frame(b"two"), &budget).unwrap();
        assert_eq!(first.begin().unwrap().as_slice(), b"one two");
    }

    #[test]
    fn last_output_frame_releases_the_budget_before_close() {
        let budget = Ioctls::with_byte_limit(PAYLOAD + 1).budget;
        let mut first = Call::Running;
        first.finish(vec![1; PAYLOAD + 1], &budget).unwrap();
        let mut second = Call::Input(BufferedInput::default());
        assert_eq!(second.append(&frame(b"x"), &budget), Err(libc::ENOSPC));
        assert_eq!(payload(&first.next().unwrap()).unwrap().len(), PAYLOAD);
        let mut completed_call = Call::Running;
        assert_eq!(completed_call.finish(vec![1], &budget), Err(libc::ENOSPC));
        assert!(matches!(completed_call.begin(), Err(libc::EALREADY)));

        assert_eq!(payload(&first.next().unwrap()).unwrap(), &[1]);
        second.append(&frame(b"x"), &budget).unwrap();
        assert!(payload(&first.next().unwrap()).unwrap().is_empty());
        assert!(matches!(first.begin(), Err(libc::EALREADY)));
    }
}
