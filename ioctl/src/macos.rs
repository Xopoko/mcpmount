use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use mcpfs_vfs::MAX_TOOL_INPUT;

use crate::lookup::{BUFFER_LIMIT, CHUNK_BYTES, Command, DIRECTORY, OpenName};
use crate::{RUN_FAILED, RUN_SUCCEEDED, RUN_TEXT, write_result};

fn filesystem(file: &File) -> io::Result<libc::statfs> {
    let mut info = MaybeUninit::uninit();
    // SAFETY: fstatfs writes into the supplied storage on success.
    if unsafe { libc::fstatfs(file.as_raw_fd(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() })
}

fn open_at(dir: &File, name: &str, flags: i32) -> io::Result<File> {
    let name = CString::new(name)?;
    // SAFETY: the name is NUL-terminated and the flags do not create files.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | flags,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn lookup(dir: &File, command: Command) -> io::Result<()> {
    let name = CString::new(command.encode())?;
    let mut info = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the name is NUL-terminated and fstatat can write the stat buffer.
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            info.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn invoke(path: &Path, input: &[u8]) -> Result<(Vec<u8>, i32)> {
    ensure!(input.len() <= MAX_TOOL_INPUT, "tool arguments exceed 8 MiB");
    let tool = File::open(path).context("opening mounted tool")?;
    let info = filesystem(&tool).context("finding the tool's mount")?;
    // SAFETY: fstatfs supplies NUL-terminated filesystem and mount names.
    let kind = unsafe { CStr::from_ptr(info.f_fstypename.as_ptr()) };
    ensure!(kind.to_bytes() == b"nfs", "tool is outside an NFS mount");
    let mount = unsafe { CStr::from_ptr(info.f_mntonname.as_ptr()) };
    let root = File::open(Path::new(OsStr::from_bytes(mount.to_bytes())))?;
    let same_mount = filesystem(&root)?.f_fsid == info.f_fsid;
    ensure!(same_mount, "tool mount changed");
    let calls = open_at(&root, DIRECTORY, libc::O_DIRECTORY).context("opening the tool channel")?;

    let mut nonce = 0u128;
    // SAFETY: nonce is writable for exactly 16 bytes.
    unsafe { libc::arc4random_buf((&mut nonce as *mut u128).cast(), size_of::<u128>()) };
    let name = OpenName {
        tool: tool.metadata()?.ino(),
        nonce,
    }
    .encode();
    let session = open_at(&calls, &name, libc::O_DIRECTORY).context("opening a tool call")?;

    let result = exchange(&session, input);
    let _ = lookup(&session, Command::Close);
    result
}

fn exchange(session: &File, input: &[u8]) -> Result<(Vec<u8>, i32)> {
    let chunks = input.chunks(CHUNK_BYTES);
    let count = chunks.len() as u32;
    for (index, chunk) in chunks.enumerate() {
        lookup(session, Command::Input(index as u32, chunk.to_vec()))
            .context("appending tool arguments")?;
    }
    lookup(session, Command::Run(count)).context("starting the tool call")?;
    for index in 0.. {
        match lookup(session, Command::Wait(index)) {
            Ok(()) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("waiting for the tool"),
        }
    }
    let mut result =
        open_at(session, &Command::Result.encode(), 0).context("opening tool result")?;
    let mut status = [0; 4];
    result
        .read_exact(&mut status)
        .context("reading tool status")?;
    let status = i32::from_le_bytes(status);
    ensure!(
        matches!(status, RUN_SUCCEEDED | RUN_FAILED | RUN_TEXT),
        "invalid tool status"
    );
    let mut bytes = Vec::new();
    result
        .take(BUFFER_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .context("reading tool result")?;
    ensure!(bytes.len() <= BUFFER_LIMIT, "tool result exceeds 64 MiB");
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
