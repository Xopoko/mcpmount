use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;

use anyhow::{Context, Result, ensure};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::{APPEND, DESCRIBE, MAX_WAIT_MS, NEXT, RUN, WAIT};
use crate::protocol::{PAYLOAD, frame, payload};
use crate::{FRAME, RUN_FAILED, RUN_SUCCEEDED, RUN_TEXT};

/// Windows client using one read-only handle for descriptor and invocation.
pub struct Client(File);

impl Client {
    pub fn open(path: &Path) -> Result<Self> {
        OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map(Self)
            .context("opening mounted tool")
    }

    fn control(&self, code: u32, input: &[u8], output: &mut [u8]) -> io::Result<()> {
        let mut written = 0;
        // SAFETY: the live HANDLE was opened synchronously. The slices remain live for
        // their exact lengths until DeviceIoControl returns and do not overlap.
        let success = unsafe {
            DeviceIoControl(
                self.0.as_raw_handle(),
                code,
                input.as_ptr().cast(),
                input.len() as u32,
                output.as_mut_ptr().cast(),
                output.len() as u32,
                &mut written,
                ptr::null_mut(),
            )
        };
        if success == 0 {
            return Err(io::Error::last_os_error());
        }
        if written as usize != output.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "short control response",
            ));
        }
        Ok(())
    }

    fn read_frames(&self, code: u32) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut buf = [0; FRAME];
        loop {
            let input = u32::try_from(bytes.len())?.to_le_bytes();
            let input = if code == DESCRIBE {
                input.as_slice()
            } else {
                &[]
            };
            self.control(code, input, &mut buf)?;
            let chunk = payload(&buf)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid control frame"))?;
            if chunk.is_empty() {
                return Ok(bytes);
            }
            bytes.extend_from_slice(chunk);
        }
    }

    pub fn describe(&self) -> Result<Vec<u8>> {
        self.read_frames(DESCRIBE)
            .context("reading mounted tool descriptor")
    }

    pub fn invoke(&self, input: &[u8]) -> Result<(Vec<u8>, i32)> {
        for chunk in input.chunks(PAYLOAD) {
            self.control(APPEND, &frame(chunk), &mut [])
                .context("appending tool arguments")?;
        }
        let mut status = [0; 4];
        self.control(RUN, &[], &mut status)
            .context("invoking mounted tool")?;
        while i32::from_le_bytes(status) == 0 {
            self.control(WAIT, &MAX_WAIT_MS.to_le_bytes(), &mut status)
                .context("waiting for mounted tool")?;
            if i32::from_le_bytes(status) == 0 {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let status = i32::from_le_bytes(status);
        ensure!(
            matches!(status, RUN_SUCCEEDED | RUN_FAILED | RUN_TEXT),
            "invalid tool status {status}"
        );
        let bytes = self
            .read_frames(NEXT)
            .context("reading mounted tool result")?;
        Ok((bytes, status))
    }
}
