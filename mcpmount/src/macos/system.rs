use std::ffi::{CStr, CString};
use std::fs::{self, File, Metadata};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinHandle;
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

fn runtime_template(base: &Path, prefix: &str) -> Result<(PathBuf, usize)> {
    let base = base
        .canonicalize()
        .with_context(|| format!("resolving runtime directory {}", base.display()))?;
    let info = base.metadata()?;
    ensure!(
        info.is_dir()
            && (info.uid() == uid() || info.uid() == 0)
            && (info.mode() & 0o022 == 0 || info.mode() & 0o1000 != 0),
        "unsafe runtime directory {}",
        base.display()
    );
    let template = base.join(format!("{prefix}XXXXXX"));
    let control = template.join(CONTROL_SOCKET);
    let path = control.to_str().context("Unix socket path must be UTF-8")?;
    ensure!(
        !path.contains([',', '<', '>', ':', '\n', '\r']),
        "unsupported character in Unix socket path {path:?}"
    );
    Ok((template, path.len()))
}

pub struct RuntimeDir(PathBuf);

impl RuntimeDir {
    pub fn create() -> Result<Self> {
        Self::create_in(&std::env::temp_dir())
    }

    fn create_in(base: &Path) -> Result<Self> {
        let prefix = runtime_prefix(std::process::id());
        let (mut template, mut socket_length) = runtime_template(base, &prefix)?;
        if socket_length > MAX_SOCKET_PATH {
            (template, socket_length) = runtime_template(Path::new("/tmp"), &prefix)?;
        }
        ensure!(
            socket_length <= MAX_SOCKET_PATH,
            "Unix socket path is too long"
        );
        let mut template = CString::new(template.as_os_str().as_bytes())?.into_bytes_with_nul();
        // SAFETY: mkdtemp changes the trailing six Xs of a writable C string.
        if unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null() {
            return Err(io::Error::last_os_error()).context("creating a private runtime directory");
        }
        let dir = CStr::from_bytes_with_nul(&template)?.to_bytes();
        let runtime = Self(Path::new(std::ffi::OsStr::from_bytes(dir)).to_owned());
        fs::set_permissions(&runtime.0, fs::Permissions::from_mode(0o700))?;
        Ok(runtime)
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

fn descriptor_path(dir: &File) -> io::Result<PathBuf> {
    let mut path = [0; libc::MAXPATHLEN as usize];
    // SAFETY: F_GETPATH writes a terminated path into a MAXPATHLEN buffer.
    unsafe {
        if libc::fcntl(dir.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Path::new(std::ffi::OsStr::from_bytes(
            CStr::from_ptr(path.as_ptr()).to_bytes(),
        ))
        .to_owned())
    }
}

fn directory_is_empty(dir: &File) -> io::Result<bool> {
    let fd = dir.try_clone()?;
    // SAFETY: fd is an open directory; fdopendir takes ownership on success.
    let stream = unsafe { libc::fdopendir(fd.as_raw_fd()) };
    if stream.is_null() {
        return Err(io::Error::last_os_error());
    }
    let _ = fd.into_raw_fd();
    // SAFETY: stream is exclusively owned until closedir, and errno is thread-local.
    unsafe {
        libc::rewinddir(stream);
        let result = loop {
            *libc::__error() = 0;
            let entry = libc::readdir(stream);
            if entry.is_null() {
                let error = *libc::__error();
                break if error == 0 {
                    Ok(true)
                } else {
                    Err(io::Error::from_raw_os_error(error))
                };
            }
            if !matches!(
                CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes(),
                b"." | b".."
            ) {
                break Ok(false);
            }
        };
        libc::closedir(stream);
        result
    }
}

fn directory_is_mountpoint(dir: &File) -> io::Result<bool> {
    #[repr(C)]
    struct DirectoryAttrs {
        length: u32,
        returned: libc::attribute_set_t,
        mount_status: u32,
    }

    let mut list = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS,
        volattr: 0,
        dirattr: libc::ATTR_DIR_MOUNTSTATUS,
        fileattr: 0,
        forkattr: 0,
    };
    let mut attrs = MaybeUninit::<DirectoryAttrs>::zeroed();
    // SAFETY: dir is open and both buffers match the requested Darwin attributes.
    let result = unsafe {
        libc::fgetattrlist(
            dir.as_raw_fd(),
            (&raw mut list).cast(),
            attrs.as_mut_ptr().cast(),
            size_of::<DirectoryAttrs>(),
            0,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: any fields the kernel did not return remain zeroed integers.
    let attrs = unsafe { attrs.assume_init() };
    Ok(attrs.length as usize == size_of::<DirectoryAttrs>()
        && attrs.returned.dirattr & libc::ATTR_DIR_MOUNTSTATUS != 0
        && attrs.mount_status & libc::DIR_MNTSTATUS_MNTPOINT != 0)
}

fn open_mountpoint(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn remove_created_mountpoint(path: &Path, original: &Identity) {
    if mount_table().is_ok_and(|table| table.iter().all(|entry| entry.path != path))
        && path
            .symlink_metadata()
            .is_ok_and(|info| info.is_dir() && Identity::of(&info) == *original)
    {
        let _ = fs::remove_dir(path);
    }
}

pub struct Mountpoint {
    path: PathBuf,
    dir: File,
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
        let checked = Identity::of(
            &path
                .symlink_metadata()
                .with_context(|| format!("checking {}", path.display()))?,
        );
        let dir = open_mountpoint(&path)
            .with_context(|| format!("opening mountpoint directory {}", path.display()))?;
        let original = Identity::of(&dir.metadata()?);
        ensure!(original == checked, "mountpoint changed during startup");
        let mut point = Self {
            path,
            dir,
            original,
            created,
        };
        point.path = descriptor_path(&point.dir).context("resolving the mountpoint path")?;
        point.validate()?;
        Ok(point)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            mount_table()?.iter().all(|entry| entry.path != self.path),
            "{} is already mounted",
            self.path.display()
        );
        let info = self.dir.metadata()?;
        ensure!(
            info.is_dir() && info.uid() == uid(),
            "mountpoint must be a directory owned by this user"
        );
        ensure!(
            Identity::of(&info) == self.original && descriptor_path(&self.dir)? == self.path,
            "mountpoint changed during startup"
        );
        ensure!(
            directory_is_empty(&self.dir)?,
            "{} is not empty",
            self.path.display()
        );
        Ok(())
    }

    pub fn verify_mounted_at(&self, path: &Path) -> Result<()> {
        let checked =
            descriptor_path(&self.dir).context("resolving the covered mountpoint directory")?;
        ensure!(
            checked == path
                && directory_is_mountpoint(&self.dir)
                    .context("checking whether NFS covers the mountpoint directory")?,
            "NFS mount at {} does not cover the checked directory {}",
            path.display(),
            checked.display()
        );
        Ok(())
    }

    pub async fn mount(
        &self,
        source: &MountSource,
        stopping: &mut watch::Receiver<bool>,
    ) -> Result<bool> {
        if *stopping.borrow() {
            return Ok(false);
        }
        self.validate()?;
        let dir = open_mountpoint(&self.path).context("reopening mountpoint before mounting")?;
        ensure!(
            Identity::of(&dir.metadata()?) == Identity::of(&self.dir.metadata()?),
            "mountpoint changed during startup"
        );
        let mut child = Command::new("/sbin/mount_nfs")
            .args(["-o", &source.options, &source.name])
            .arg(&self.path)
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
                Ok(true)
            }
            outcome => {
                // Reap the helper before looking for a partially completed mount.
                child.start_kill()?;
                timeout(UNMOUNT_TIMEOUT, child.wait())
                    .await
                    .context("stopping mount_nfs timed out")??;
                ensure!(outcome.is_none(), "mount_nfs timed out");
                Ok(false)
            }
        }
    }
}

impl Drop for Mountpoint {
    fn drop(&mut self) {
        if self.created
            && let Ok(path) = descriptor_path(&self.dir)
        {
            remove_created_mountpoint(&path, &self.original);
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
                .context("mcpmount requires macOS 26 or later (funmount is unavailable)")?,
        })
    }

    pub fn mounted(&self, point: &Mountpoint) -> Result<Option<Mounted>> {
        mount_table()
            .context("reading the mount table")?
            .into_iter()
            .find(|entry| entry.kind == b"nfs" && entry.source == self.name.as_bytes())
            .map(|entry| {
                let root = open_mount_root(&entry, &point.dir)
                    .with_context(|| format!("opening NFS root {}", entry.path.display()))?;
                Ok(Mounted {
                    entry,
                    root: Arc::new(root),
                    funmount: self.funmount,
                    unmounting: None,
                    ordinary_unmount_error: None,
                })
            })
            .transpose()
    }
}

pub struct Mounted {
    entry: MountEntry,
    root: Arc<File>,
    funmount: Funmount,
    unmounting: Option<JoinHandle<io::Result<()>>>,
    ordinary_unmount_error: Option<anyhow::Error>,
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

    pub async fn unmount(&mut self) -> Result<()> {
        loop {
            if !self
                .present()
                .context("reading the mount table before unmounting")?
            {
                return Ok(());
            }
            let worker = self.unmounting.get_or_insert_with(|| {
                let funmount = self.funmount;
                let root = self.root.clone();
                let force = self.ordinary_unmount_error.is_some();
                tokio::task::spawn_blocking(move || unmount_fd(funmount, &root, force))
            });
            let joined = timeout(UNMOUNT_TIMEOUT, worker)
                .await
                .context("unmount timed out")?;
            self.unmounting = None;
            let result = joined
                .context("unmount worker")
                .and_then(|result| result.context("unmounting by descriptor"));
            let Err(error) = result else {
                return Ok(());
            };
            if let Some(ordinary) = self.ordinary_unmount_error.take() {
                let Some(current) = self
                    .current()
                    .context("reading the mount table after unmounting")?
                else {
                    return Ok(());
                };
                bail!(
                    "{} is still mounted after umount ({ordinary:#}) and forced umount ({error:#})",
                    current.path.display()
                );
            }
            self.ordinary_unmount_error = Some(error);
        }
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

fn open_mount_root(entry: &MountEntry, mountpoint: &File) -> Result<File> {
    const FLAGS: libc::c_int = libc::O_EVTONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
    let direct = File::options()
        .read(true)
        .custom_flags(FLAGS)
        .open(&entry.path)
        .and_then(|root| check_mount_root(root, entry.fsid));
    match direct {
        Ok(root) => Ok(root),
        Err(direct_error) => {
            // SAFETY: mountpoint is open; lookup of "." crosses into the mounted root.
            let fd = unsafe {
                libc::openat(
                    mountpoint.as_raw_fd(),
                    c".".as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC | FLAGS,
                )
            };
            let root = if fd < 0 {
                Err(io::Error::last_os_error())
            } else {
                // SAFETY: openat returned a new descriptor owned by this caller.
                check_mount_root(unsafe { File::from_raw_fd(fd) }, entry.fsid)
            };
            root.with_context(|| {
                format!(
                    "absolute-path open failed: {direct_error}; opening by mountpoint descriptor"
                )
            })
        }
    }
}

fn check_mount_root(root: File, fsid: Fsid) -> io::Result<File> {
    let fd = root.as_raw_fd();
    let mut stats = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: stats is writable and root keeps fd open.
    if unsafe { libc::fstatfs(fd, stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { stats.assume_init().f_fsid } != fsid {
        return Err(io::Error::other("mount identity changed"));
    }
    Ok(root)
}

fn unmount_fd(unmount: Funmount, root: &File, force: bool) -> io::Result<()> {
    let flags = if force { libc::MNT_FORCE } else { 0 };
    // SAFETY: root holds the descriptor of the verified NFS mount.
    if unsafe { unmount(root.as_raw_fd(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_directory_only_falls_back_for_a_long_socket_path() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let base = temp.path().canonicalize().unwrap();
        let runtime = RuntimeDir::create_in(&base).unwrap();
        assert_eq!(runtime.0.parent(), Some(base.as_path()));

        let long = base.join("x".repeat(MAX_SOCKET_PATH));
        fs::create_dir(&long).unwrap();
        let fallback = RuntimeDir::create_in(&long).unwrap();
        assert_eq!(fallback.0.parent(), Some(base.parent().unwrap()));

        assert!(RuntimeDir::create_in(&base.join("missing")).is_err());
        let unsafe_path = base.join("invalid,name");
        fs::create_dir(&unsafe_path).unwrap();
        assert!(RuntimeDir::create_in(&unsafe_path).is_err());
    }
}
