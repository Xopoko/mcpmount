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
use nfs3_server::vfs::{
    DirEntryPlus, FileHandleU64, NextResult, NfsReadFileSystem, ReadDirPlusIterator, ReadResult,
};
use tokio::sync::{Notify, Semaphore, watch};

use super::calls::{ACK_ID, Calls, DIRECTORY_ID};
use super::ids::{Ids, ListedEntry, Listing, ROOT};

const FETCH_SLOTS: usize = 6;
const FETCH_QUEUE: usize = 24;
const SNAPSHOT_IDLE: Duration = Duration::from_secs(1);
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

struct Slot {
    state: Mutex<SlotState<Arc<Snapshot>>>,
    ready: Notify,
    deadline: Instant,
}

struct SlotState<T> {
    result: Option<Result<T, nfsstat3>>,
    used: Instant,
    retry_until: Instant,
}

impl<T: Clone> SlotState<T> {
    fn reusable(&self, now: Instant) -> bool {
        now < self.retry_until || now.duration_since(self.used) < SNAPSHOT_IDLE
    }

    fn adopt(&mut self, now: Instant, read: bool) -> Option<Result<T, nfsstat3>> {
        let result = self.result.clone()?;
        if result.is_ok() && (read || now < self.retry_until) {
            // A successful retry must leave time for ACCESS and READ.
            self.used = now;
        }
        Some(result)
    }

    fn defer(&mut self, now: Instant) {
        self.retry_until = self.retry_until.max(now + RETRY_GRACE);
    }

    fn ready_snapshot(&self, now: Instant) -> Option<T> {
        self.result
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .filter(|_| self.reusable(now))
            .cloned()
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
        let pending = self
            .admitted
            .clone()
            .try_acquire_owned()
            .map_err(|_| NFS3ERR_IO)?;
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
    stopping: watch::Sender<bool>,
    hold: Duration,
    fetch_window: Duration,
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
            fetches: FetchQueue::new(FETCH_SLOTS, FETCH_QUEUE),
            stopping: watch::channel(false).0,
            hold: HOLD.min(request_timeout),
            fetch_window: FETCH_WINDOW.min(request_timeout),
        })
    }

    pub fn expire(&self) {
        self.calls.expire();
        let now = Instant::now();
        self.snapshots.lock().unwrap().retain(|_, slot| {
            Arc::strong_count(slot) > 1 || slot.state.lock().unwrap().reusable(now)
        });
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
            let pending = if let Some(slot) = snapshots.get(&ino) {
                let mut state = slot.state.lock().unwrap();
                match &state.result {
                    None => Some(slot.clone()),
                    Some(result)
                        if state.reusable(now) || result.as_ref().is_ok_and(|s| s.immutable) =>
                    {
                        return state.adopt(now, read).unwrap();
                    }
                    Some(_) => None,
                }
            } else {
                None
            };
            if let Some(slot) = pending {
                slot
            } else {
                snapshots.remove(&ino);
                let deadline = now + self.fetch_window;
                let resource = self.is_resource(ino)?;
                let fetch = if resource {
                    Some(
                        self.fetches
                            .submit(deadline, open_snapshot(self.vfs.clone(), ino))?,
                    )
                } else {
                    None
                };
                let slot = Arc::new(Slot {
                    state: Mutex::new(SlotState {
                        result: None,
                        retry_until: now,
                        used: now,
                    }),
                    ready: Notify::new(),
                    deadline,
                });
                snapshots.insert(ino, slot.clone());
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
                    state.used = Instant::now();
                    state.result = Some(result);
                    fetching.ready.notify_waiters();
                });
                slot
            }
        };
        let ready = slot.ready.notified();
        if let Some(result) = slot.state.lock().unwrap().adopt(Instant::now(), read) {
            return result;
        }
        let hold_until = slot.deadline.min(Instant::now() + self.hold);
        tokio::select! {
            _ = stop.wait_for(|stop| *stop) => return Err(NFS3ERR_IO),
            _ = tokio::time::timeout_at(hold_until.into(), ready) => {}
        }
        let now = Instant::now();
        let mut state = slot.state.lock().unwrap();
        if let Some(result) = state.adopt(now, read) {
            result
        } else if now >= slot.deadline {
            Err(NFS3ERR_IO)
        } else {
            state.defer(now);
            Err(NFS3ERR_JUKEBOX)
        }
    }

    fn listing_attrs(&self, id: u64, ino: u64) -> Result<Option<fattr3>, nfsstat3> {
        if !self.is_resource(ino)? {
            return self.attrs(id, ino, None).map(Some);
        }
        let snapshot = self.snapshots.lock().unwrap().get(&ino).and_then(|slot| {
            let state = slot.state.lock().unwrap();
            state.ready_snapshot(Instant::now())
        });
        snapshot
            .map(|snapshot| self.attrs(id, ino, Some(snapshot.fh)))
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
            self.calls.result(id, true, |packet| {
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

    #[test]
    fn concurrent_adoption_keeps_retry_protection_and_ready_zero_size() {
        let start = Instant::now();
        let mut state = SlotState {
            result: None,
            used: start,
            retry_until: start,
        };
        assert_eq!(state.ready_snapshot(start), None);
        state.defer(start + HOLD);
        assert_eq!(state.ready_snapshot(start + HOLD), None);
        state.used = start + Duration::from_secs(4);
        state.result = Some(Ok(0));
        assert_eq!(state.adopt(state.used, false).unwrap().ok(), Some(0));
        assert_eq!(
            state.ready_snapshot(start + Duration::from_secs(7)),
            Some(0)
        );
        assert_eq!(state.ready_snapshot(start + HOLD + RETRY_GRACE), None);
        state.used = start + HOLD + RETRY_GRACE;
        state.result = Some(Err(NFS3ERR_IO));
        assert_eq!(state.ready_snapshot(state.used), None);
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
            Err(NFS3ERR_IO)
        ));
        let second = tokio::spawn(second);
        assert!(!second.is_finished());
        release.send(()).unwrap();
        assert!(first.await.unwrap().is_ok());
        assert_eq!(second.await.unwrap().ok(), Some(7));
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
