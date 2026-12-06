use std::io;
use std::mem::MaybeUninit;
use std::time::Duration;

pub(crate) struct ProcessGroup(Option<libc::pid_t>);

impl ProcessGroup {
    pub(crate) fn new(pid: u32) -> Self {
        Self(Some(pid as libc::pid_t))
    }

    pub(crate) async fn wait_for_exit(&self) -> io::Result<()> {
        let Some(pid) = self.0 else {
            return Ok(());
        };
        loop {
            match exited(pid) {
                Ok(true) => return Ok(()),
                Ok(false) => tokio::time::sleep(Duration::from_millis(25)).await,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    pub(crate) fn terminate(&mut self) {
        if let Some(pid) = self.0.take() {
            // SAFETY: a negative PID addresses precisely this child's process group.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn exited(pid: libc::pid_t) -> io::Result<bool> {
    let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: waitid can write a siginfo_t. WNOWAIT keeps the PID allocated
    // until the rest of the process group has been stopped.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as _,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // The zeroed si_pid stays zero when there is no state change.
    Ok(unsafe { info.assume_init().si_pid() } == pid)
}
