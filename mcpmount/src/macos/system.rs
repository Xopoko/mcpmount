use std::ffi::{CStr, CString};
use std::fs::{self, File, Metadata};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::watch;
use tokio::time::timeout;

const MOUNT_TIMEOUT: Duration = Duration::from_secs(15);
const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(3);
const CONTROL_TIMEOUT: Duration = Duration::from_millis(750);
const MAX_SOCKET_PATH: usize = 103;
const MOUNT_OPTIONS: &str = "vers=3,proto=ticotsord,ro,nobrowse,nofollow,locallocks,rdirplus,soft,intr,timeo=10,retrans=5,deadtimeout=10,retrycnt=0,actimeo=1,mutejukebox";
const NFS_SOCKET: &str = "nfs.sock";
const CONTROL_SOCKET: &str = "control.sock";

pub struct Signals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
}

impl Signals {
    pub fn install() -> io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    pub async fn wait(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
            _ = self.hangup.recv() => {}
        }
    }
}

fn uid() -> u32 {
    // SAFETY: geteuid takes no arguments.
    unsafe { libc::geteuid() }
}

fn runtime_prefix(pid: u32) -> String {
    format!("mcpmount-{pid}.")
}

fn usable_path(path: &Path) -> bool {
    path.to_str().is_some_and(|path| {
        path.len() <= MAX_SOCKET_PATH && !path.contains([',', '<', '>', ':', '\n', '\r'])
    })
}

pub struct RuntimeDir(PathBuf);

impl RuntimeDir {
    pub fn create() -> Result<Self> {
        let prefix = runtime_prefix(std::process::id());
        for base in [std::env::temp_dir(), PathBuf::from("/tmp")] {
            let Ok(base) = base.canonicalize() else {
                continue;
            };
            let Ok(info) = base.metadata() else {
                continue;
            };
            if (info.uid() != uid() && info.uid() != 0)
                || (info.mode() & 0o022 != 0 && info.mode() & 0o1000 == 0)
            {
                continue;
            }
            let template = base.join(format!("{prefix}XXXXXX"));
            if !usable_path(&template.join(CONTROL_SOCKET)) {
                continue;
            }
            let mut template = CString::new(template.as_os_str().as_bytes())?.into_bytes_with_nul();
            // SAFETY: mkdtemp changes the trailing six Xs of a writable C string.
            if unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null() {
                continue;
            }
            let dir = CStr::from_bytes_with_nul(&template)?.to_bytes();
            let runtime = Self(Path::new(std::ffi::OsStr::from_bytes(dir)).to_owned());
            fs::set_permissions(&runtime.0, fs::Permissions::from_mode(0o700))?;
            return Ok(runtime);
        }
        bail!("could not create a private runtime directory under TMPDIR or /tmp");
    }

    pub fn nfs_path(&self) -> PathBuf {
        self.0.join(NFS_SOCKET)
    }

    pub fn bind_nfs(&self) -> io::Result<UnixListener> {
        self.bind(NFS_SOCKET)
    }

    pub fn bind_control(&self) -> io::Result<UnixListener> {
        self.bind(CONTROL_SOCKET)
    }

    fn bind(&self, name: &str) -> io::Result<UnixListener> {
        let path = self.0.join(name);
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(listener)
    }
}

impl Drop for RuntimeDir {
    fn drop(&mut self) {
        for name in [NFS_SOCKET, CONTROL_SOCKET] {
            let _ = fs::remove_file(self.0.join(name));
        }
        let _ = fs::remove_dir(&self.0);
    }
}

pub async fn receive_stop(listener: &UnixListener) -> io::Result<()> {
    loop {
        let (mut client, _) = listener.accept().await?;
        if client.peer_cred().is_ok_and(|cred| cred.uid() == uid())
            && timeout(CONTROL_TIMEOUT, client.read_u8())
                .await
                .is_ok_and(|byte| matches!(byte, Ok(b'S')))
        {
            let _ = timeout(CONTROL_TIMEOUT, client.write_all(b"K")).await;
            return Ok(());
        }
    }
}

pub async fn unmount_pid(pid: u32) -> Result<()> {
    ensure!(
        pid > 0 && pid <= i32::MAX as u32 && pid != std::process::id(),
        "invalid mount process ID"
    );
    let prefix = runtime_prefix(pid);
    let matches_pid = |path: &Path| {
        path.file_name().is_some_and(|name| {
            name.as_bytes().starts_with(prefix.as_bytes()) && name.len() == prefix.len() + 6
        })
    };
    let mut candidates = Vec::new();
    for base in [std::env::temp_dir(), PathBuf::from("/tmp")] {
        let Ok(entries) = base.read_dir() else {
            continue;
        };
        candidates.extend(
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| matches_pid(path)),
        );
    }
    // An active mount exposes its socket path even if TMPDIR differs in
    // the terminal issuing the stop request.
    for entry in mount_table().unwrap_or_default() {
        if entry.kind == b"nfs"
            && let Some(path) = entry
                .source
                .strip_prefix(b"<")
                .and_then(|path| path.strip_suffix(b">:/"))
            && let Some(dir) = Path::new(std::ffi::OsStr::from_bytes(path))
                .parent()
                .filter(|dir| matches_pid(dir))
        {
            candidates.push(dir.to_owned());
        }
    }
    candidates.sort_unstable();
    candidates.dedup();
    for path in candidates {
        let Ok(info) = path.symlink_metadata() else {
            continue;
        };
        if !info.is_dir() || info.uid() != uid() || info.mode() & 0o777 != 0o700 {
            continue;
        }
        let attempt = async {
            let mut stream = UnixStream::connect(path.join(CONTROL_SOCKET)).await?;
            let peer = stream.peer_cred()?;
            ensure!(
                peer.uid() == uid() && peer.pid() == Some(pid as i32),
                "unexpected mount process"
            );
            stream.write_all(b"S").await?;
            ensure!(stream.read_u8().await? == b'K', "mount refused to stop");
            Ok::<_, anyhow::Error>(())
        };
        if timeout(CONTROL_TIMEOUT, attempt)
            .await
            .is_ok_and(|result| result.is_ok())
        {
            return Ok(());
        }
    }
    bail!("no mcpmount listening for PID {pid}");
}

type Fsid = libc::fsid_t;

struct MountEntry {
    path: PathBuf,
    source: Vec<u8>,
    kind: Vec<u8>,
    fsid: Fsid,
}

unsafe extern "C" {
    #[cfg_attr(target_arch = "x86_64", link_name = "getmntinfo_r_np$INODE64")]
    fn getmntinfo_r_np(table: *mut *mut libc::statfs, flags: libc::c_int) -> libc::c_int;
}

fn mount_table() -> io::Result<Vec<MountEntry>> {
    let mut table = std::ptr::null_mut();
    // SAFETY: the reentrant call gives this caller an allocated table on success.
    let count = unsafe { getmntinfo_r_np(&mut table, libc::MNT_NOWAIT) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the table holds count statfs entries with terminated name fields.
    let entries = unsafe {
        let entries = std::slice::from_raw_parts(table, count as usize)
            .iter()
            .map(|entry| MountEntry {
                path: PathBuf::from(std::ffi::OsStr::from_bytes(
                    CStr::from_ptr(entry.f_mntonname.as_ptr()).to_bytes(),
                )),
                source: CStr::from_ptr(entry.f_mntfromname.as_ptr())
                    .to_bytes()
                    .to_vec(),
                kind: CStr::from_ptr(entry.f_fstypename.as_ptr())
                    .to_bytes()
                    .to_vec(),
                fsid: entry.f_fsid,
            })
            .collect();
        libc::free(table.cast());
        entries
    };
    Ok(entries)
}

#[derive(PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
}

impl Identity {
    fn of(info: &Metadata) -> Self {
        Self {
            device: info.dev(),
            inode: info.ino(),
        }
    }
}

pub struct Mountpoint {
    path: PathBuf,
    original: Identity,
    created: bool,
}

impl Mountpoint {
    pub fn prepare(path: &Path) -> Result<Self> {
        let path = std::path::absolute(path)?;
        let parent = path
            .parent()
            .context("mountpoint must have a parent")?
            .canonicalize()?;
        let path = parent.join(
            path.file_name()
                .context("mountpoint must be a named directory")?,
        );
        ensure!(
            mount_table()?.iter().all(|entry| entry.path != path),
            "{} is already mounted",
            path.display()
        );
        let created = match fs::create_dir(&path) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
            Err(error) => {
                return Err(error).with_context(|| format!("creating {}", path.display()));
            }
        };
        let original = Identity::of(&path.symlink_metadata()?);
        let mut point = Self {
            path,
            original,
            created,
        };
        point.path = point.validate()?;
        Ok(point)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn validate(&self) -> Result<PathBuf> {
        ensure!(
            mount_table()?.iter().all(|entry| entry.path != self.path),
            "{} is already mounted",
            self.path.display()
        );
        let dir = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.path)
            .with_context(|| format!("opening mountpoint directory {}", self.path.display()))?;
        let info = dir.metadata()?;
        ensure!(
            info.is_dir() && info.uid() == uid(),
            "mountpoint must be a directory owned by this user"
        );
        ensure!(
            Identity::of(&info) == self.original,
            "mountpoint changed during startup"
        );
        let mut path = [0; libc::MAXPATHLEN as usize];
        // SAFETY: F_GETPATH writes a terminated path into a MAXPATHLEN buffer.
        if unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) } == -1 {
            return Err(io::Error::last_os_error()).context("resolving the mountpoint path");
        }
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(
            unsafe { CStr::from_ptr(path.as_ptr()) }.to_bytes(),
        ));
        ensure!(
            mount_table()?.iter().all(|entry| entry.path != path),
            "{} is already mounted",
            path.display()
        );
        ensure!(
            path.read_dir()?.next().transpose()?.is_none(),
            "{} is not empty",
            path.display()
        );
        Ok(path)
    }

    pub async fn mount(
        &self,
        source: &MountSource,
        stopping: &mut watch::Receiver<bool>,
    ) -> Result<Option<PathBuf>> {
        if *stopping.borrow() {
            return Ok(None);
        }
        let path = self.validate()?;
        let mut child = Command::new("/sbin/mount_nfs")
            .args(["-o", &source.options, &source.name])
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut stderr = child.stderr.take().expect("piped mount stderr").take(8192);
        let mut diagnostic = Vec::new();
        let outcome = tokio::select! {
            biased;
            _ = stopping.wait_for(|requested| *requested) => None,
            result = timeout(MOUNT_TIMEOUT, async {
                let (status, _) = tokio::try_join!(child.wait(), stderr.read_to_end(&mut diagnostic))?;
                Ok::<_, io::Error>(status)
            }) => Some(result),
        };
        match outcome {
            Some(Ok(status)) => {
                let status = status?;
                ensure!(
                    status.success(),
                    "{status}: {}",
                    String::from_utf8_lossy(&diagnostic).trim_end()
                );
                Ok(Some(path))
            }
            outcome => {
                // Reap the helper before looking for a partially completed mount.
                child.start_kill()?;
                timeout(UNMOUNT_TIMEOUT, child.wait())
                    .await
                    .context("stopping mount_nfs timed out")??;
                ensure!(outcome.is_none(), "mount_nfs timed out");
                Ok(None)
            }
        }
    }
}

impl Drop for Mountpoint {
    fn drop(&mut self) {
        if self.created
            && mount_table().is_ok_and(|table| table.iter().all(|entry| entry.path != self.path))
            && self
                .path
                .symlink_metadata()
                .is_ok_and(|info| info.is_dir() && Identity::of(&info) == self.original)
        {
            let _ = fs::remove_dir(&self.path);
        }
    }
}

pub struct MountSource {
    name: String,
    options: String,
    funmount: Funmount,
}

impl MountSource {
    pub fn new(path: &Path) -> Result<Self> {
        let path = path.to_str().expect("checked Unix socket path");
        Ok(Self {
            name: format!("<{path}>:/"),
            options: format!("{MOUNT_OPTIONS},port={path},mountport={path}"),
            funmount: descriptor_unmount()
                .context("macOS does not provide funmount, required to unmount safely")?,
        })
    }

    pub fn mounted(&self) -> io::Result<Option<Mounted>> {
        Ok(mount_table()?
            .into_iter()
            .find(|entry| entry.kind == b"nfs" && entry.source == self.name.as_bytes())
            .map(|entry| Mounted {
                entry,
                funmount: self.funmount,
            }))
    }
}

pub struct Mounted {
    entry: MountEntry,
    funmount: Funmount,
}

impl Mounted {
    pub fn path(&self) -> &Path {
        &self.entry.path
    }

    pub fn present(&self) -> io::Result<bool> {
        Ok(self.current()?.is_some())
    }

    fn current(&self) -> io::Result<Option<MountEntry>> {
        Ok(mount_table()?.into_iter().find(|entry| {
            entry.fsid == self.entry.fsid
                && entry.kind == self.entry.kind
                && entry.source == self.entry.source
        }))
    }

    pub async fn unmount(&self) -> Result<()> {
        let mut ordinary = None;
        for force in [false, true] {
            let Some(entry) = self.current()? else {
                return Ok(());
            };
            let funmount = self.funmount;
            let result = timeout(
                UNMOUNT_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    unmount_fd(funmount, &entry.path, entry.fsid, force)
                }),
            )
            .await
            .context("unmount timed out")
            .and_then(|joined| joined.context("unmount worker"))
            .and_then(|result| result.context("unmounting by descriptor"));
            let Some(current) = self.current()? else {
                return Ok(());
            };
            if force {
                bail!(
                    "{} is still mounted after umount ({ordinary:?}) and forced umount ({result:?})",
                    current.path.display()
                );
            }
            ordinary = Some(result);
        }
        unreachable!()
    }
}

type Funmount = unsafe extern "C" fn(libc::c_int, libc::c_int) -> libc::c_int;

fn descriptor_unmount() -> Option<Funmount> {
    // SAFETY: only resolve the system function with the declared Darwin signature.
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"funmount".as_ptr()) };
    if symbol.is_null() {
        return None;
    }
    Some(unsafe { std::mem::transmute::<*mut libc::c_void, Funmount>(symbol) })
}

fn unmount_fd(unmount: Funmount, path: &Path, fsid: Fsid, force: bool) -> io::Result<()> {
    let root = File::options()
        .read(true)
        .custom_flags(libc::O_EVTONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let fd = root.as_raw_fd();
    let mut stats = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: stats is writable and fd stays owned until unmount returns.
    if unsafe { libc::fstatfs(fd, stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { stats.assume_init().f_fsid } != fsid {
        return Err(io::Error::other("mount identity changed"));
    }
    if unsafe { unmount(fd, if force { libc::MNT_FORCE } else { 0 }) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
