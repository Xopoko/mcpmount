use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use winfsp::{U16CStr, U16CString};

pub fn for_current_user() -> Result<Vec<u8>> {
    let sid = current_sid().context("getting the mounting user's SID")?;
    // OWNER RIGHTS replaces the owner's implicit WRITE_DAC permission.
    descriptor(format!(
        "O:{sid}G:{sid}D:P(A;;FRFX;;;OW)(A;;FRFX;;;{sid})(A;;FR;;;SY)"
    ))
}

pub fn for_stop_pipe() -> Result<Vec<u8>> {
    let sid = current_sid().context("getting the mounting user's SID")?;
    descriptor(format!("D:P(A;;GRGW;;;{sid})"))
}

fn descriptor(sddl: String) -> Result<Vec<u8>> {
    let sddl = U16CString::from_str(sddl)?;
    let (mut descriptor, mut len) = (null_mut(), 0);
    // Windows allocates a self-relative descriptor on success.
    unsafe {
        check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            &mut len,
        ))
        .context("building the volume security descriptor")?;
        let bytes = std::slice::from_raw_parts(descriptor.cast::<u8>(), len as usize).to_vec();
        LocalFree(descriptor);
        Ok(bytes)
    }
}

fn current_sid() -> io::Result<String> {
    let mut token = null_mut();
    // Query a real process token handle, then allocate aligned space for TOKEN_USER and its SID.
    unsafe {
        check(OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY,
            &mut token,
        ))?;
        let token = OwnedHandle::from_raw_handle(token);
        let mut size = 0;
        GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut size);
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        ))?;

        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut text = null_mut();
        check(ConvertSidToStringSidW(user.User.Sid, &mut text))?;
        let sid = U16CStr::from_ptr_str(text).to_string_lossy();
        LocalFree(text.cast());
        Ok(sid)
    }
}

pub fn check(result: windows_sys::core::BOOL) -> io::Result<()> {
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn owned_handle(handle: windows_sys::Win32::Foundation::HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // Only APIs returning a newly owned handle or NULL use this helper.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}
