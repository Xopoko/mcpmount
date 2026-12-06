use std::collections::HashMap;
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
use nfs3_server::tcp::{after_jukebox_reply, after_reply};
use nfs3_server::vfs::{
    DirEntryPlus, FileHandleU64, NextResult, NfsReadFileSystem, ReadDirPlusIterator, ReadResult,
};
use tokio::sync::{Notify, Semaphore, TryAcquireError, watch};

use super::calls::{ACK_ID, Calls, DIRECTORY_ID};
use super::ids::{Ids, ListedEntry, Listing, ROOT};

const FETCH_SLOTS: usize = 6;
const FETCH_QUEUE: usize = 24;
const SNAPSHOT_WAITERS: usize = 6;
const SNAPSHOT_IDLE: Duration = Duration::from_secs(1);
const DISCLOSED_SIZE_HOLD: Duration = Duration::from_secs(2);
const HOLD: Duration = Duration::from_secs(3);
// With three 3-second holds and Darwin's 4, 8 and 16-second backoffs,
// the last retry arrives around 37 seconds. Leave time to publish the result.
const FETCH_WINDOW: Duration = Duration::from_secs(34);
const RETRY_GRACE: Duration = Duration::from_secs(16 + 2);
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

struct Disclosure<T> {
    snapshot: Arc<T>,
    until: Instant,
    pending: usize,
}

struct SnapshotReply<T> {
    snapshot: Arc<T>,
    attributes: bool,
}

struct Slot {
    state: Mutex<SlotState<Snapshot>>,
    ready: Notify,
}

impl Slot {
    fn reply(
        self: &Arc<Self>,
        result: Result<SnapshotReply<Snapshot>, nfsstat3>,
    ) -> Result<SnapshotReply<Snapshot>, nfsstat3> {
        let reply = result?;
        if reply.attributes {
            self.after_disclosure(&reply.snapshot);
        }
        Ok(reply)
    }

    fn after_disclosure(self: &Arc<Self>, snapshot: &Arc<Snapshot>) {
        let slot = self.clone();
        let snapshot = snapshot.clone();
        if let Err(hook) = after_reply(move |sent| {
            slot.state
                .lock()
                .unwrap()
                .finish_disclosure(&snapshot, Instant::now(), sent);
            slot.ready.notify_waiters();
        }) {
            hook(true);
        }
    }

    fn defer(self: &Arc<Self>, state: &mut SlotState<Snapshot>, now: Instant) -> nfsstat3 {
        state.defer(now);
        let slot = self.clone();
        let _ = after_jukebox_reply(move |sent| {
            if sent {
                slot.state.lock().unwrap().defer(Instant::now());
            }
        });
        NFS3ERR_JUKEBOX
    }
}

struct SlotState<T> {
    result: Option<Result<Arc<T>, nfsstat3>>,
    used: Instant,
    retry_until: Instant,
    deadline: Instant,
    // A refresh can run while Darwin still has the previously disclosed size.
    disclosed: Option<Disclosure<T>>,
}

impl<T> SlotState<T> {
    fn reusable(&self, now: Instant) -> bool {
        now < self.retry_until || now.duration_since(self.used) < SNAPSHOT_IDLE
    }

    fn adopt(&mut self, now: Instant, read: bool) -> Option<Result<SnapshotReply<T>, nfsstat3>> {
        if let Some(held) = self.held(now)
            && !self.is_current(&held.snapshot)
        {
            return read.then(|| {
                Ok(SnapshotReply {
                    snapshot: held.snapshot.clone(),
                    attributes: false,
                })
            });
        }
        let result = self.result.clone()?;
        match result {
            Ok(snapshot) => {
                if read || now < self.retry_until {
                    // A successful retry must leave time for ACCESS and READ.
                    self.used = now;
                }
                Some(Ok(SnapshotReply {
                    snapshot: self.disclose(snapshot, now),
                    attributes: true,
                }))
            }
            Err(error) => {
                self.retry_until = self.retry_until.min(now + SNAPSHOT_IDLE);
                Some(Err(error))
            }
        }
    }

    fn held(&self, now: Instant) -> Option<&Disclosure<T>> {
        self.disclosed
            .as_ref()
            .filter(|held| held.pending > 0 || now < held.until)
    }

    fn is_current(&self, snapshot: &Arc<T>) -> bool {
        matches!(&self.result, Some(Ok(current)) if Arc::ptr_eq(current, snapshot))
    }

    fn complete(&mut self, now: Instant, result: Result<Arc<T>, nfsstat3>) {
        self.used = self.held(now).map_or(now, |held| now.max(held.until));
        self.result = Some(result);
    }

    fn disclose(&mut self, snapshot: Arc<T>, now: Instant) -> Arc<T> {
        if let Some(held) = &mut self.disclosed
            && Arc::ptr_eq(&held.snapshot, &snapshot)
        {
            held.pending += 1;
        } else {
            debug_assert!(self.held(now).is_none());
            self.disclosed = Some(Disclosure {
                snapshot: snapshot.clone(),
                until: now,
                pending: 1,
            });
        }
        snapshot
    }

    fn finish_disclosure(&mut self, snapshot: &Arc<T>, now: Instant, sent: bool) {
        let refresh_ready = self.result.is_some() && !self.is_current(snapshot);
        if let Some(held) = &mut self.disclosed
            && Arc::ptr_eq(&held.snapshot, snapshot)
        {
            held.pending -= 1;
            if sent {
                held.until = held.until.max(now + DISCLOSED_SIZE_HOLD);
                if refresh_ready {
                    self.used = self.used.max(held.until);
                }
            }
        }
    }

    fn retain(&mut self, now: Instant) -> bool {
        if self.held(now).is_none() {
            self.disclosed = None;
        }
        self.disclosed.is_some() || self.reusable(now)
    }

    fn defer(&mut self, now: Instant) {
        self.retry_until = self.retry_until.max(now + RETRY_GRACE);
    }

    fn listing_snapshot(&mut self, now: Instant) -> Option<Arc<T>> {
        let snapshot = self
            .result
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .filter(|_| self.reusable(now))?
            .clone();
        if self
            .held(now)
            .is_some_and(|held| !Arc::ptr_eq(&held.snapshot, &snapshot))
        {
            return None;
        }
        Some(self.disclose(snapshot, now))
    }
}

struct FetchQueue {
    admitted: Arc<Semaphore>,
    running: Arc<Semaphore>,
}

impl FetchQueue {
    fn new(running: usize, queued: usize) -> Self {
        Self {
            admitted: Arc::new(Semaphore::new(running + queued)),
            running: Arc::new(Semaphore::new(running)),
        }
    }

    fn submit<T, F: Future<Output = Result<T, nfsstat3>>>(
        &self,
        deadline: Instant,
        fetch: F,
    ) -> Result<impl Future<Output = Result<T, nfsstat3>> + use<T, F>, nfsstat3> {
        if Instant::now() >= deadline {
            return Err(NFS3ERR_IO);
        }
        let pending = self
            .admitted
            .clone()
            .try_acquire_owned()
            .map_err(|err| match err {
                TryAcquireError::NoPermits => NFS3ERR_JUKEBOX,
                TryAcquireError::Closed => NFS3ERR_IO,
            })?;
        let running = self.running.clone();
        Ok(async move {
            let _pending = pending;
            tokio::time::timeout_at(deadline.into(), async move {
                let _running = running.acquire_owned().await.map_err(|_| NFS3ERR_IO)?;
                if Instant::now() >= deadline {
                    return Err(NFS3ERR_IO);
                }
                let result = fetch.await;
                if Instant::now() < deadline {
                    result
                } else {
                    Err(NFS3ERR_IO)
                }
            })
            .await
            .map_err(|_| NFS3ERR_IO)?
        })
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
    fetches: FetchQueue,
    snapshot_waiters: Semaphore,
    stopping: watch::Sender<bool>,
}

impl Adapter {
    pub fn new(vfs: Arc<Vfs>) -> Result<Self, FsError> {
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
            fetches: FetchQueue::new(FETCH_SLOTS, FETCH_QUEUE),
            snapshot_waiters: Semaphore::new(SNAPSHOT_WAITERS),
            stopping: watch::channel(false).0,
        })
    }

    pub fn expire(&self) {
        self.calls.expire();
        let now = Instant::now();
        self.snapshots.lock().unwrap().retain(|_, slot| {
            let retained = slot.state.lock().unwrap().retain(now);
            retained || Arc::strong_count(slot) > 1
        });
    }

    pub fn shutdown(&self) {
        self.calls.shutdown();
        self.stopping.send_replace(true);
        self.snapshots.lock().unwrap().clear();
    }

    async fn snapshot(&self, ino: u64, read: bool) -> Result<SnapshotReply<Snapshot>, nfsstat3> {
        let request_timeout = self
            .vfs
            .fetch_request_timeout(ino)
            .map_err(filesystem_error)?;
        let cap = |window: Duration| request_timeout.map_or(window, |timeout| window.min(timeout));
        let hold_until = Instant::now() + cap(HOLD);
        let mut stop = self.stopping.subscribe();
        if *stop.borrow() {
            return Err(NFS3ERR_IO);
        }
        let resource = request_timeout.is_some();
        let slot = {
            let mut snapshots = self.snapshots.lock().unwrap();
            let now = Instant::now();
            let existing = snapshots.get(&ino);
            let slot = existing.cloned().unwrap_or_else(|| {
                Arc::new(Slot {
                    state: Mutex::new(SlotState {
                        result: None,
                        retry_until: now,
                        used: now,
                        deadline: now,
                        disclosed: None,
                    }),
                    ready: Notify::new(),
                })
            });
            let mut state = slot.state.lock().unwrap();
            if read && state.held(now).is_some()
                || state.result.as_ref().is_some_and(|result| {
                    state.reusable(now) || result.as_ref().is_ok_and(|snapshot| snapshot.immutable)
                })
            {
                if let Some(result) = state.adopt(now, read) {
                    drop(state);
                    return slot.reply(result);
                }
            } else if existing.is_none() || state.result.is_some() {
                let deadline = now + cap(FETCH_WINDOW);
                let fetch = if resource {
                    Some(
                        self.fetches
                            .submit(deadline, open_snapshot(self.vfs.clone(), ino))?,
                    )
                } else {
                    None
                };
                state.result = None;
                state.retry_until = now;
                state.deadline = deadline;
                if existing.is_none() {
                    snapshots.insert(ino, slot.clone());
                }
                let fetching = slot.clone();
                let vfs = self.vfs.clone();
                let mut stop = stop.clone();
                tokio::spawn(async move {
                    let result = tokio::select! {
                        biased;
                        _ = stop.wait_for(|stop| *stop) => Err(NFS3ERR_IO),
                        result = async {
                            match fetch {
                                Some(fetch) => fetch.await,
                                None => open_snapshot(vfs, ino).await,
                            }
                        } => result,
                    };
                    let mut state = fetching.state.lock().unwrap();
                    state.complete(Instant::now(), result);
                    fetching.ready.notify_waiters();
                });
            }
            drop(state);
            slot
        };
        let mut permit = None;
        loop {
            let ready = slot.ready.notified();
            let wake = {
                let now = Instant::now();
                let mut state = slot.state.lock().unwrap();
                if let Some(result) = state.adopt(now, read) {
                    drop(state);
                    return slot.reply(result);
                }
                let wake = if state.result.is_none() && now < state.deadline {
                    state.deadline.min(hold_until)
                } else if let Some(held) = state.held(now) {
                    if held.pending > 0 {
                        hold_until
                    } else {
                        held.until
                    }
                } else {
                    return Err(NFS3ERR_IO);
                };
                if now >= hold_until || wake > hold_until {
                    return Err(slot.defer(&mut state, now));
                }
                if resource && permit.is_none() {
                    let Ok(acquired) = self.snapshot_waiters.try_acquire() else {
                        return Err(slot.defer(&mut state, now));
                    };
                    permit = Some(acquired);
                }
                wake
            };
            tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => return Err(NFS3ERR_IO),
                _ = tokio::time::timeout_at(wake.into(), ready) => {}
            }
        }
    }

    fn listing_attrs(&self, id: u64, ino: u64) -> Result<Option<fattr3>, nfsstat3> {
        if !self.is_resource(ino)? {
            return self.attrs(id, ino, None).map(Some);
        }
        let Some(slot) = self.snapshots.lock().unwrap().get(&ino).cloned() else {
            return Ok(None);
        };
        let snapshot = slot.state.lock().unwrap().listing_snapshot(Instant::now());
        snapshot
            .map(|snapshot| {
                slot.after_disclosure(&snapshot);
                self.attrs(id, ino, Some(snapshot.fh))
            })
            .transpose()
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
        if dir > ACK_ID && !Calls::is_result(dir) && name == b"close" {
            return self.calls.close(dir);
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
    ) -> Result<(post_op_attr, Vec<u8>, bool), nfsstat3> {
        let count = count.min(MAX_READ);
        let (attr, bytes, include_attr) = if id < DIRECTORY_ID {
            let entry = self.ids.entry(id)?;
            if entry.kind == FileKind::Directory {
                return Err(NFS3ERR_ISDIR);
            }
            let SnapshotReply {
                snapshot,
                attributes,
            } = self.snapshot(entry.ino, true).await?;
            let attr = self.attrs(id, entry.ino, Some(snapshot.fh))?;
            let bytes = self
                .vfs
                .read(entry.ino, snapshot.fh, offset, count)
                .map_err(filesystem_error)?;
            (attr, bytes.as_ref().to_vec(), attributes)
        } else if Calls::is_result(id) {
            self.calls.result(id, true, |packet| {
                (
                    self.attributes(id, FileKind::File, packet.size(), 0o400),
                    packet.read(offset, count),
                    true,
                )
            })?
        } else if id == ACK_ID {
            (
                self.attributes(id, FileKind::File, 0, 0o400),
                Vec::new(),
                true,
            )
        } else {
            self.calls.check_dir(id)?;
            return Err(NFS3ERR_ISDIR);
        };
        let eof = offset.saturating_add(bytes.len() as u64) >= attr.size;
        let attr = if include_attr {
            post_op_attr::Some(attr)
        } else {
            post_op_attr::None
        };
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
                Some(fs.snapshot(ino, false).await?.snapshot.fh)
            } else {
                None
            };
            return fs.attrs(id, ino, snapshot);
        }
        if Calls::is_result(id) {
            return fs.calls.result(id, false, |packet| {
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
            .map_err(|error| (error, post_op_attr::None))
    }

    async fn readdirplus(
        &self,
        dir: &Self::Handle,
        cookie: u64,
    ) -> Result<impl ReadDirPlusIterator<Self::Handle>, nfsstat3> {
        let id = dir.as_u64();
        let children = if id < DIRECTORY_ID {
            self.0.ids.page(id, cookie)?
        } else {
            self.0.calls.check_dir(id)?;
            let parent = if id == DIRECTORY_ID {
                ROOT
            } else {
                DIRECTORY_ID
            };
            Listing::new(id, parent, cookie, 0..0)?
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
    children: Listing,
}

impl Entries<'_> {
    fn entry(&self, entry: ListedEntry) -> Result<DirEntryPlus<FileHandleU64>, nfsstat3> {
        let ListedEntry { id, cookie, dot } = entry;
        let (name, name_attributes) = if id < DIRECTORY_ID {
            let target = self.adapter.ids.entry(id)?;
            let name = dot.map_or(target.name.as_slice(), |name| name).to_vec();
            (name, self.adapter.listing_attrs(id, target.ino)?)
        } else {
            let attr = self.adapter.attributes(id, FileKind::Directory, 0, 0o500);
            (dot.unwrap().to_vec(), Some(attr))
        };
        Ok(DirEntryPlus {
            fileid: id,
            name: filename3(Opaque::owned(name)),
            cookie,
            name_attributes,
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

async fn open_snapshot(vfs: Arc<Vfs>, ino: u64) -> FetchResult {
    let opened = vfs.open(ino).await.map_err(filesystem_error)?;
    Ok(Arc::new(Snapshot {
        vfs,
        ino,
        fh: opened.fh,
        immutable: opened.immutable,
    }))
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn local_scripts_ignore_the_first_servers_fetch_timeout() {
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let mut args = [
            "/mount",
            "--server",
            "fixture",
            "stdio://",
            "--request-timeout",
            "0.000000001",
            "--command",
            "python3",
        ]
        .map(std::ffi::OsString::from)
        .to_vec();
        args.push(fixture.into());
        let (_, servers, timeout) = mcpfs_vfs::parse_mount(&args).unwrap();
        let mut options = mcpfs_vfs::MountOptions::posix("mcpfs");
        options.request_timeout = timeout;
        let (vfs, sessions) = Vfs::connect(servers, options, None).await.unwrap();
        let adapter = Adapter::new(vfs).unwrap();

        let search = adapter.lookup_id(ROOT, b"search").await.unwrap();
        let server = adapter.lookup_id(ROOT, b"fixture").await.unwrap();
        let tools = adapter.lookup_id(server, b"tools").await.unwrap();
        let tool = adapter.lookup_id(tools, b"do_stuff").await.unwrap();
        for id in [search, tool] {
            let (_, bytes, eof) = adapter.read_id(id, 0, MAX_READ).await.unwrap();
            assert!(bytes.starts_with(b"#!/bin/bash\n"));
            assert!(eof);
        }
        adapter.shutdown();
        sessions.shutdown().await.unwrap();
    }

    fn pending(start: Instant) -> SlotState<u32> {
        SlotState {
            result: None,
            used: start,
            retry_until: start,
            deadline: start + FETCH_WINDOW,
            disclosed: None,
        }
    }

    fn adopt_sent(state: &mut SlotState<u32>, now: Instant, read: bool) -> SnapshotReply<u32> {
        let reply = state.adopt(now, read).unwrap().unwrap();
        if reply.attributes {
            state.finish_disclosure(&reply.snapshot, now, true);
        }
        reply
    }

    #[test]
    fn successful_retry_keeps_protection_and_discloses_zero_size() {
        let start = Instant::now();
        let mut state = pending(start);
        assert_eq!(state.listing_snapshot(start), None);
        state.defer(start + HOLD);
        assert_eq!(state.listing_snapshot(start + HOLD), None);
        let fetched = start + Duration::from_secs(4);
        state.complete(fetched, Ok(Arc::new(0)));
        assert_eq!(*adopt_sent(&mut state, fetched, false).snapshot, 0);
        let listed = start + Duration::from_secs(7);
        let snapshot = state.listing_snapshot(listed).unwrap();
        assert_eq!(*snapshot, 0);
        state.finish_disclosure(&snapshot, listed, true);
        assert_eq!(state.listing_snapshot(start + HOLD + RETRY_GRACE), None);
    }

    #[test]
    fn getattr_waits_for_the_disclosed_size_before_adopting_a_refresh() {
        let start = Instant::now();
        let mut state = pending(start);
        state.complete(start, Ok(Arc::new(60)));
        assert_eq!(*adopt_sent(&mut state, start, false).snapshot, 60);
        let until = start + DISCLOSED_SIZE_HOLD;
        let fetched = start + Duration::from_millis(1100);
        state.complete(fetched, Ok(Arc::new(3)));
        assert!(state.adopt(fetched, false).is_none());
        assert_eq!(*state.adopt(fetched, true).unwrap().unwrap().snapshot, 60);
        assert!(state.reusable(until + SNAPSHOT_IDLE - Duration::from_millis(1)));
        assert_eq!(*adopt_sent(&mut state, until, false).snapshot, 3);
        let read = adopt_sent(&mut state, until, true);
        assert_eq!(*read.snapshot, 3);
        assert!(read.attributes);
    }

    #[test]
    fn reads_renew_the_hold_only_while_the_disclosed_snapshot_is_current() {
        let start = Instant::now();
        let mut state = pending(start);
        state.complete(start, Ok(Arc::new(60)));
        adopt_sent(&mut state, start, false);
        let reading = start + Duration::from_millis(250);
        assert!(adopt_sent(&mut state, reading, true).attributes);
        let until = reading + DISCLOSED_SIZE_HOLD;
        let later = reading + Duration::from_millis(1500);
        state.result = None;
        let inflight = state.adopt(later, true).unwrap().unwrap();
        assert_eq!(*inflight.snapshot, 60);
        assert!(!inflight.attributes);
        state.complete(later, Ok(Arc::new(3)));
        let superseded = state.adopt(later, true).unwrap().unwrap();
        assert_eq!(*superseded.snapshot, 60);
        assert!(!superseded.attributes);
        assert_eq!(state.held(later).unwrap().until, until);
        assert_eq!(state.held(later).unwrap().pending, 0);
        assert_eq!(*adopt_sent(&mut state, until, true).snapshot, 3);
    }

    #[test]
    fn listings_require_a_current_reusable_snapshot() {
        let start = Instant::now();
        let mut state = pending(start);
        state.complete(start, Ok(Arc::new(0)));
        let snapshot = state.listing_snapshot(start).unwrap();
        assert_eq!(*snapshot, 0);
        state.finish_disclosure(&snapshot, start, true);
        let later = start + SNAPSHOT_IDLE;
        assert_eq!(state.listing_snapshot(later), None);
        state.result = None;
        assert_eq!(state.listing_snapshot(later), None);
        state.complete(later, Ok(Arc::new(3)));
        assert_eq!(state.listing_snapshot(later), None);
        assert_eq!(
            state.listing_snapshot(start + DISCLOSED_SIZE_HOLD),
            Some(Arc::new(3))
        );
    }

    #[test]
    fn getattr_waits_for_the_disclosed_size_before_returning_a_fetch_error() {
        let start = Instant::now();
        let mut state = pending(start);
        state.complete(start, Ok(Arc::new(60)));
        adopt_sent(&mut state, start, false);
        let fetched = start + SNAPSHOT_IDLE;
        state.complete(fetched, Err(NFS3ERR_IO));
        assert!(state.adopt(fetched, false).is_none());
        assert!(matches!(
            state.adopt(start + DISCLOSED_SIZE_HOLD, false),
            Some(Err(NFS3ERR_IO))
        ));
    }

    #[test]
    fn delayed_reply_starts_the_hold_when_sent() {
        let start = Instant::now();
        let mut state = pending(start);
        state.complete(start, Ok(Arc::new(60)));
        let reply = state.adopt(start, false).unwrap().unwrap();
        let sent = start + Duration::from_millis(2100);
        state.complete(start + SNAPSHOT_IDLE, Ok(Arc::new(3)));
        assert!(state.adopt(sent, false).is_none());
        assert_eq!(*state.adopt(sent, true).unwrap().unwrap().snapshot, 60);

        state.finish_disclosure(&reply.snapshot, sent, true);
        let until = sent + DISCLOSED_SIZE_HOLD;
        assert!(
            state
                .adopt(until - Duration::from_millis(1), false)
                .is_none()
        );
        assert!(state.reusable(until));
        assert_eq!(*adopt_sent(&mut state, until, false).snapshot, 3);
    }

    #[test]
    fn dropped_replies_release_the_pending_hold_without_renewing_it() {
        let start = Instant::now();
        let mut state = pending(start);
        state.complete(start, Ok(Arc::new(60)));
        let first = state.adopt(start, false).unwrap().unwrap();
        let second = state.adopt(start, true).unwrap().unwrap();
        let now = start + DISCLOSED_SIZE_HOLD;
        state.complete(now, Ok(Arc::new(3)));

        state.finish_disclosure(&first.snapshot, now, false);
        assert!(state.adopt(now, false).is_none());
        state.finish_disclosure(&second.snapshot, now, false);
        assert_eq!(*adopt_sent(&mut state, now, false).snapshot, 3);
    }

    #[test]
    fn a_delivered_error_only_survives_the_idle_window() {
        let start = Instant::now();
        let mut state = pending(start);
        state.defer(start + HOLD);
        let now = start + Duration::from_secs(8);
        state.used = now - SNAPSHOT_IDLE;
        state.result = Some(Err(NFS3ERR_IO));
        assert_eq!(state.listing_snapshot(now), None);
        assert!(matches!(state.adopt(now, false), Some(Err(NFS3ERR_IO))));
        assert!(state.retain(now));
        assert!(!state.retain(now + SNAPSHOT_IDLE));
    }

    #[tokio::test]
    async fn queue_rejects_overflow_and_starts_queued_work_when_a_slot_frees() {
        let queue = FetchQueue::new(1, 1);
        let deadline = Instant::now() + Duration::from_secs(5);
        let (started, running) = oneshot::channel();
        let (release, held) = oneshot::channel();
        let first = tokio::spawn(
            queue
                .submit(deadline, async {
                    started.send(()).unwrap();
                    held.await.unwrap();
                    Ok(())
                })
                .unwrap(),
        );
        running.await.unwrap();
        let second = queue.submit(deadline, async { Ok(7) }).unwrap();
        assert!(matches!(
            queue.submit(deadline, async { Ok(()) }),
            Err(NFS3ERR_JUKEBOX)
        ));
        assert!(matches!(
            queue.submit(Instant::now(), async { Ok(()) }),
            Err(NFS3ERR_IO)
        ));
        let second = tokio::spawn(second);
        assert!(!second.is_finished());
        release.send(()).unwrap();
        assert!(first.await.unwrap().is_ok());
        assert_eq!(second.await.unwrap().ok(), Some(7));
        queue.admitted.close();
        assert!(matches!(
            queue.submit(deadline, async { Ok(()) }),
            Err(NFS3ERR_IO)
        ));
    }

    #[tokio::test]
    async fn queue_wait_and_fetch_share_the_initial_deadline() {
        let queue = FetchQueue::new(1, 1);
        let (started, running) = oneshot::channel();
        let first = tokio::spawn(
            queue
                .submit(Instant::now() + Duration::from_secs(5), async {
                    started.send(()).unwrap();
                    std::future::pending::<Result<(), nfsstat3>>().await
                })
                .unwrap(),
        );
        running.await.unwrap();
        let deadline = Instant::now() + Duration::from_millis(10);
        let queued = queue
            .submit(deadline, async {
                panic!("expired work must not reach the server");
            })
            .unwrap();
        let queued: Result<(), _> = queued.await;
        assert!(matches!(queued, Err(NFS3ERR_IO)));
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let deadline = Instant::now() + Duration::from_millis(10);
        let running = queue
            .submit(deadline, std::future::pending::<Result<(), _>>())
            .unwrap();
        assert!(matches!(running.await, Err(NFS3ERR_IO)));
    }
}
