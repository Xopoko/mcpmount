use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;

use tokio::process::{Child, Command};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
};

pub(in crate::stdio) struct Job(OwnedHandle);

impl Job {
    pub(in crate::stdio) fn spawn(command: &mut Command) -> io::Result<(Child, Self)> {
        let job = Self::new()?;
        // A launcher can spawn Python immediately. Assign the job before the initial
        // thread runs so every descendant inherits the job.
        let mut child = command
            .creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
            .spawn()?;
        if let Err(error) = job.attach_and_resume(&child) {
            let _ = child.start_kill();
            return Err(error);
        }
        Ok((child, job))
    }

    fn new() -> io::Result<Self> {
        // The unnamed job handle is private and is never inherited.
        let job = Self(unsafe { own(CreateJobObjectW(null(), null()))? });
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // The job handle and the full information structure are live for this call.
        unsafe {
            check(SetInformationJobObject(
                job.0.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of_val(&limits) as u32,
            ))?;
        }
        Ok(job)
    }

    fn attach_and_resume(&self, child: &Child) -> io::Result<()> {
        let process = child.raw_handle().expect("newly spawned child handle");
        let pid = child.id().expect("newly spawned child PID");
        // Both handles stay live and the child was spawned suspended.
        unsafe { check(AssignProcessToJobObject(self.0.as_raw_handle(), process))? };
        let thread = initial_thread(pid)?;
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(in crate::stdio) fn terminate(&self) -> io::Result<()> {
        unsafe { check(TerminateJobObject(self.0.as_raw_handle(), 1)) }
    }
}

fn initial_thread(pid: u32) -> io::Result<OwnedHandle> {
    // Rust's stable process API exposes the process handle. The thread snapshot
    // locates its initial thread while the process is still suspended.
    unsafe {
        let snapshot = own(CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0))?;
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        check(Thread32First(snapshot.as_raw_handle(), &mut entry))?;
        loop {
            if entry.th32OwnerProcessID == pid {
                return own(OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID));
            }
            if Thread32Next(snapshot.as_raw_handle(), &mut entry) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

unsafe fn own(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        // The caller supplies an owned Win32 handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}
