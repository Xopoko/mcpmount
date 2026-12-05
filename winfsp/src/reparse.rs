use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use anyhow::{Result, ensure};
use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_SYMLINK;

/// A symlink to the installed shim keeps the process image on the underlying disk.
pub fn shim_link(path: &Path) -> Result<Vec<u8>> {
    encode_shim_link(&path.canonicalize()?)
}

pub(crate) fn encode_shim_link(path: &Path) -> Result<Vec<u8>> {
    let wide: Vec<_> = path.as_os_str().encode_wide().collect();
    let verbatim: Vec<_> = r"\\?\".encode_utf16().collect();
    let unc: Vec<_> = r"\\?\UNC\".encode_utf16().collect();
    let (substitute_prefix, print_prefix, tail) =
        if let Some(tail) = wide.strip_prefix(unc.as_slice()) {
            (r"\??\UNC\", r"\\", tail)
        } else if let Some(tail) = wide.strip_prefix(verbatim.as_slice()) {
            (r"\??\", "", tail)
        } else if let Some(tail) = wide.strip_prefix(&[b'\\' as u16; 2]) {
            (r"\??\UNC\", r"\\", tail)
        } else {
            (r"\??\", "", wide.as_slice())
        };
    let substitute: Vec<_> = substitute_prefix
        .encode_utf16()
        .chain(tail.iter().copied())
        .collect();
    let print: Vec<_> = print_prefix
        .encode_utf16()
        .chain(tail.iter().copied())
        .collect();
    let substitute_len = u16::try_from(substitute.len() * 2)?;
    let print_len = u16::try_from(print.len() * 2)?;
    let data_len = 12 + usize::from(substitute_len) + usize::from(print_len);
    ensure!(
        data_len + 8 <= 16 * 1024,
        "shim path exceeds the reparse buffer limit"
    );

    let mut buffer = Vec::with_capacity(data_len + 8);
    buffer.extend(IO_REPARSE_TAG_SYMLINK.to_le_bytes());
    buffer.extend((data_len as u16).to_le_bytes());
    buffer.extend(0u16.to_le_bytes());
    buffer.extend(0u16.to_le_bytes());
    buffer.extend(substitute_len.to_le_bytes());
    buffer.extend(substitute_len.to_le_bytes());
    buffer.extend(print_len.to_le_bytes());
    buffer.extend(0u32.to_le_bytes()); // Absolute target.
    for unit in substitute.iter().chain(&print) {
        buffer.extend(unit.to_le_bytes());
    }
    Ok(buffer)
}
