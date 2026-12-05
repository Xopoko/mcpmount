use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use mcpfs_ioctl::lookup::{Command, DIRECTORY, OpenName};
use mcpfs_vfs::{Attr, FileKind, FsError, InodeKind, Vfs};
use nfs3_server::nfs3_types::nfs3::nfsstat3::*;
use nfs3_server::nfs3_types::nfs3::{
    FSF3_HOMOGENEOUS, FSINFO3resok, fattr3, filename3, ftype3, nfspath3, nfsstat3, nfstime3,
    post_op_attr, specdata3,
};
use nfs3_server::nfs3_types::rpc::auth_unix;
use nfs3_server::nfs3_types::xdr_codec::Opaque;
use nfs3_server::vfs::{
    DirEntryPlus, FileHandleU64, NextResult, NfsReadFileSystem, ReadDirPlusIterator, ReadResult,
};
use tokio::sync::{Notify, Semaphore, watch};

use super::calls::{ACK_ID, Calls, DIRECTORY_ID};
use super::ids::{Ids, ROOT};

const FETCH_SLOTS: usize = 6;
const SNAPSHOT_IDLE: Duration = Duration::from_secs(1);
const HOLD: Duration = Duration::from_secs(3);
// Darwin can back off between retries for 16 seconds. Preserve a fetched
// snapshot until a waiting RPC has a chance to adopt it.
const RETRY_WINDOW: Duration = Duration::from_secs(32);
const MAX_READ: u32 = 1024 * 1024;

struct Snapshot {
    vfs: Arc<Vfs>,
    ino: u64,
    fh: u64,
    immutable: bool,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        self.vfs.release(self.ino, self.fh);
    }
}

type FetchResult = Result<Arc<Snapshot>, nfsstat3>;

struct Slot {
    state: Mutex<SlotState>,
    ready: Notify,
}

struct SlotState {
    result: Option<FetchResult>,
    used: Instant,
    deferred: bool,
}

impl SlotState {
    fn fresh(&self, now: Instant) -> bool {
        now.duration_since(self.used)
            < if self.deferred {
                RETRY_WINDOW
            } else {
                SNAPSHOT_IDLE
            }
    }
}

pub struct Adapter {
    vfs: Arc<Vfs>,
    ids: Ids,
    calls: Calls,
    uid: u32,
    gid: u32,
    mounted: nfstime3,
    snapshots: Mutex<HashMap<u64, Arc<Slot>>>,
    fetches: Arc<Semaphore>,
    stopping: watch::Sender<bool>,
    hold: Duration,
}

impl Adapter {
    pub fn new(vfs: Arc<Vfs>, request_timeout: Duration) -> Result<Self, FsError> {
        let ids = Ids::build(|ino| {
            vfs.readdir(ino, 2).map(|entries| {
                entries.map(|entry| (entry.ino, entry.name.as_bytes().to_vec(), entry.kind))
            })
        })?;
        // SAFETY: these getters take no arguments.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        Ok(Self {
            vfs,
            ids,
            calls: Calls::new(),
            uid,
            gid,
            mounted: nfs_time(SystemTime::now()),
            snapshots: Mutex::default(),
            fetches: Arc::new(Semaphore::new(FETCH_SLOTS)),
            stopping: watch::channel(false).0,
            hold: HOLD.min(request_timeout),
        })
    }

    pub fn expire(&self) {
        self.calls.expire();
        let now = Instant::now();
        self.snapshots
            .lock()
            .unwrap()
            .retain(|_, slot| Arc::strong_count(slot) > 1 || slot.state.lock().unwrap().fresh(now));
    }

    pub fn shutdown(&self) {
        self.calls.shutdown();
        self.stopping.send_replace(true);
        self.snapshots.lock().unwrap().clear();
    }

    async fn snapshot(&self, ino: u64, read: bool) -> FetchResult {
        let mut stop = self.stopping.subscribe();
        if *stop.borrow() {
            return Err(NFS3ERR_IO);
        }
        let slot = {
            let mut snapshots = self.snapshots.lock().unwrap();
            let now = Instant::now();
            let mut stale = false;
            if let Some(slot) = snapshots.get(&ino) {
                let mut state = slot.state.lock().unwrap();
                match &state.result {
                    None => {}
                    Some(result)
                        if state.fresh(now) || result.as_ref().is_ok_and(|s| s.immutable) =>
                    {
                        let result = result.clone();
                        if state.deferred || read {
                            // A retried LOOKUP or GETATTR must also leave time
                            // for the ensuing ACCESS and READ to adopt the data.
                            state.used = now;
                            state.deferred = false;
                        }
                        return result;
                    }
                    Some(_) => stale = true,
                }
            }
            if stale {
                snapshots.remove(&ino);
            }
            if let Some(slot) = snapshots.get(&ino) {
                slot.clone()
            } else {
                let resource = self.is_resource(ino)?;
                let permit = if resource {
                    Some(
                        self.fetches
                            .clone()
                            .try_acquire_owned()
                            .map_err(|_| NFS3ERR_JUKEBOX)?,
                    )
                } else {
                    None
                };
                let slot = Arc::new(Slot {
                    state: Mutex::new(SlotState {
                        result: None,
                        deferred: false,
                        used: now,
                    }),
                    ready: Notify::new(),
                });
                snapshots.insert(ino, slot.clone());
                let fetching = slot.clone();
                let vfs = self.vfs.clone();
                let mut stop = stop.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let result = tokio::select! {
                        biased;
                        _ = stop.wait_for(|stop| *stop) => Err(NFS3ERR_IO),
                        result = vfs.open(ino) => result
                            .map(|opened| Arc::new(Snapshot {
                                vfs,
                                ino,
                                fh: opened.fh,
                                immutable: opened.immutable,
                            }))
                            .map_err(filesystem_error),
                    };
                    let mut state = fetching.state.lock().unwrap();
                    state.used = Instant::now();
                    state.result = Some(result);
                    fetching.ready.notify_waiters();
                });
                slot
            }
        };
        let ready = slot.ready.notified();
        let pending = slot.state.lock().unwrap().result.is_none();
        if pending {
            tokio::select! {
                _ = stop.wait_for(|stop| *stop) => return Err(NFS3ERR_IO),
                _ = tokio::time::timeout(self.hold, ready) => {}
            }
        }
        let mut state = slot.state.lock().unwrap();
        if let Some(result) = &state.result {
            let result = result.clone();
            if state.deferred || read {
                state.used = Instant::now();
                state.deferred = false;
            }
            result
        } else {
            state.deferred = true;
            Err(NFS3ERR_JUKEBOX)
        }
    }

    fn attrs(&self, id: u64, ino: u64, fh: Option<u64>) -> Result<fattr3, nfsstat3> {
        let Attr {
            size,
            perm,
            kind,
            nlink,
            timestamp,
            modified,
            ..
        } = self.vfs.attr(ino, fh).map_err(filesystem_error)?;
        let mut attr = self.attributes(id, kind, size, perm.into());
        attr.nlink = if kind == FileKind::Directory {
            nlink
        } else {
            1
        };
        attr.atime = nfs_time(timestamp);
        attr.mtime = nfs_time(modified);
        attr.ctime = attr.mtime;
        Ok(attr)
    }

    fn attributes(&self, id: u64, kind: FileKind, size: u64, mode: u32) -> fattr3 {
        fattr3 {
            type_: match kind {
                FileKind::Directory => ftype3::NF3DIR,
                FileKind::File => ftype3::NF3REG,
            },
            nlink: if kind == FileKind::Directory { 2 } else { 1 },
            mode,
            uid: self.uid,
            gid: self.gid,
            size,
            used: size,
            rdev: specdata3::default(),
            fsid: 1,
            fileid: id,
            atime: self.mounted,
            mtime: self.mounted,
            ctime: self.mounted,
        }
    }

    fn is_resource(&self, ino: u64) -> Result<bool, nfsstat3> {
        Ok(matches!(
            self.vfs.inode_kind(ino).map_err(filesystem_error)?,
            InodeKind::Resource | InodeKind::SkillFile
        ))
    }

    async fn lookup_id(&self, dir: u64, name: &[u8]) -> Result<u64, nfsstat3> {
        if dir < DIRECTORY_ID {
            return if dir == ROOT && name == DIRECTORY.as_bytes() {
                Ok(DIRECTORY_ID)
            } else {
                self.ids.lookup(dir, name)
            };
        }
        self.calls.check_dir(dir)?;
        match name {
            b"." => return Ok(dir),
            b".." => {
                return Ok(if dir == DIRECTORY_ID {
                    ROOT
                } else {
                    DIRECTORY_ID
                });
            }
            _ => {}
        }
        let name = std::str::from_utf8(name).map_err(|_| NFS3ERR_NOENT)?;
        if dir == DIRECTORY_ID {
            let open = OpenName::parse(name).ok_or(NFS3ERR_NOENT)?;
            let ino = self.ids.entry(open.tool)?.ino;
            if self.vfs.inode_kind(ino).map_err(filesystem_error)? != InodeKind::Tool {
                return Err(NFS3ERR_NOENT);
            }
            return self.calls.open(open, ino);
        }
        let command = Command::parse(name).ok_or(NFS3ERR_NOENT)?;
        self.calls.command(&self.vfs, dir, command).await
    }

    async fn read_id(
        &self,
        id: u64,
        offset: u64,
        count: u32,
    ) -> Result<(fattr3, Vec<u8>, bool), nfsstat3> {
        let count = count.min(MAX_READ);
        let (attr, bytes) = if id < DIRECTORY_ID {
            let entry = self.ids.entry(id)?;
            if entry.kind == FileKind::Directory {
                return Err(NFS3ERR_ISDIR);
            }
            let snapshot = self.snapshot(entry.ino, true).await?;
            let attr = self.attrs(id, entry.ino, Some(snapshot.fh))?;
            let bytes = self
                .vfs
                .read(entry.ino, snapshot.fh, offset, count)
                .map_err(filesystem_error)?;
            (attr, bytes.as_ref().to_vec())
        } else if Calls::is_result(id) {
            self.calls.result(id, |packet| {
                (
                    self.attributes(id, FileKind::File, packet.size(), 0o400),
                    packet.read(offset, count),
                )
            })?
        } else if id == ACK_ID {
            (self.attributes(id, FileKind::File, 0, 0o400), Vec::new())
        } else {
            self.calls.check_dir(id)?;
            return Err(NFS3ERR_ISDIR);
        };
        let eof = offset.saturating_add(bytes.len() as u64) >= attr.size;
        Ok((attr, bytes, eof))
    }
}

pub struct NfsAdapter(pub Arc<Adapter>);

impl NfsReadFileSystem for NfsAdapter {
    type Handle = FileHandleU64;

    fn root_dir(&self) -> Self::Handle {
        ROOT.into()
    }

    fn authorize(&self, auth: Option<&auth_unix>) -> bool {
        auth.is_some_and(|auth| auth.uid == self.0.uid || auth.uid == 0)
    }

    async fn lookup(
        &self,
        dir: &Self::Handle,
        name: &filename3<'_>,
    ) -> Result<Self::Handle, nfsstat3> {
        self.0
            .lookup_id(dir.as_u64(), name.0.as_ref())
            .await
            .map(Into::into)
    }

    async fn getattr(&self, handle: &Self::Handle) -> Result<fattr3, nfsstat3> {
        let id = handle.as_u64();
        let fs = &self.0;
        if id < DIRECTORY_ID {
            let ino = fs.ids.entry(id)?.ino;
            let snapshot = if fs.is_resource(ino)? {
                Some(fs.snapshot(ino, false).await?)
            } else {
                None
            };
            return fs.attrs(id, ino, snapshot.as_ref().map(|snapshot| snapshot.fh));
        }
        if Calls::is_result(id) {
            return fs.calls.result(id, |packet| {
                fs.attributes(id, FileKind::File, packet.size(), 0o400)
            });
        }
        if id == ACK_ID {
            return Ok(fs.attributes(id, FileKind::File, 0, 0o400));
        }
        fs.calls.check_dir(id)?;
        Ok(fs.attributes(id, FileKind::Directory, 0, 0o500))
    }

    async fn read(
        &self,
        handle: &Self::Handle,
        offset: u64,
        count: u32,
    ) -> Result<(Vec<u8>, bool), nfsstat3> {
        self.0
            .read_id(handle.as_u64(), offset, count)
            .await
            .map(|(_, bytes, eof)| (bytes, eof))
    }

    async fn read_with_attributes(
        &self,
        handle: &Self::Handle,
        offset: u64,
        count: u32,
    ) -> ReadResult {
        self.0
            .read_id(handle.as_u64(), offset, count)
            .await
            .map(|(attr, bytes, eof)| (post_op_attr::Some(attr), bytes, eof))
            .map_err(|error| (error, post_op_attr::None))
    }

    async fn readdirplus(
        &self,
        dir: &Self::Handle,
        cookie: u64,
    ) -> Result<impl ReadDirPlusIterator<Self::Handle>, nfsstat3> {
        let id = dir.as_u64();
        let children = if id < DIRECTORY_ID {
            self.0.ids.page(id, cookie, usize::MAX)?.0
        } else {
            self.0.calls.check_dir(id)?;
            if cookie != 0 {
                return Err(NFS3ERR_BAD_COOKIE);
            }
            0..0
        };
        Ok(Entries {
            adapter: &self.0,
            children,
        })
    }

    async fn readlink(&self, _id: &Self::Handle) -> Result<nfspath3<'_>, nfsstat3> {
        Err(NFS3ERR_INVAL)
    }

    async fn fsinfo(&self, handle: &Self::Handle) -> Result<FSINFO3resok, nfsstat3> {
        Ok(FSINFO3resok {
            obj_attributes: post_op_attr::Some(self.getattr(handle).await?),
            rtmax: MAX_READ,
            rtpref: 128 * 1024,
            rtmult: 4096,
            wtmax: 0,
            wtpref: 0,
            wtmult: 0,
            dtpref: 16 * 1024,
            maxfilesize: u64::MAX,
            time_delta: nfstime3 {
                seconds: 0,
                nseconds: 1,
            },
            properties: FSF3_HOMOGENEOUS,
        })
    }
}

struct Entries<'a> {
    adapter: &'a Adapter,
    children: Range<u64>,
}

impl Entries<'_> {
    fn entry(&self, id: u64) -> Result<DirEntryPlus<FileHandleU64>, nfsstat3> {
        let entry = self.adapter.ids.entry(id)?;
        let attr = self.adapter.attrs(id, entry.ino, None)?;
        let unknown_size = attr.size == 0 && self.adapter.is_resource(entry.ino)?;
        Ok(DirEntryPlus {
            fileid: id,
            name: filename3(Opaque::owned(entry.name.clone())),
            cookie: id,
            name_attributes: (!unknown_size).then_some(attr),
            name_handle: Some(id.into()),
        })
    }
}

impl ReadDirPlusIterator<FileHandleU64> for Entries<'_> {
    async fn next(&mut self) -> NextResult<DirEntryPlus<FileHandleU64>> {
        match self.children.next() {
            Some(id) => match self.entry(id) {
                Ok(entry) => NextResult::Ok(entry),
                Err(error) => NextResult::Err(error),
            },
            None => NextResult::Eof,
        }
    }
}

fn filesystem_error(error: FsError) -> nfsstat3 {
    match error {
        FsError::NotFound | FsError::BadHandle => NFS3ERR_STALE,
        FsError::NotDirectory => NFS3ERR_NOTDIR,
        FsError::IsDirectory => NFS3ERR_ISDIR,
        _ => NFS3ERR_IO,
    }
}

fn nfs_time(time: SystemTime) -> nfstime3 {
    let elapsed = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    nfstime3 {
        seconds: u32::try_from(elapsed.as_secs()).unwrap_or(u32::MAX),
        nseconds: elapsed.subsec_nanos(),
    }
}
