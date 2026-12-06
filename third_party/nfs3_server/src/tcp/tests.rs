// Modified in mcpmount, from nfs3_server.
#![allow(clippy::unwrap_used)]

use std::io::{self, ErrorKind};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use nfs3_types::nfs3::{
    self as nfs, ACCESS3_READ, ACCESS3args, ACCESS3res, CREATE3args, LINK3args, LOOKUP3args,
    MKNOD3args, NFS_PROGRAM, READDIR3args, READDIR3res, READDIRPLUS3args, READDIRPLUS3res,
    READLINK3args, READLINK3res, cookieverf3, createhow3, diropargs3, fattr3, filename3,
    mknoddata3, nfs_fh3, nfspath3, nfsstat3, sattr3,
};
use nfs3_types::rpc::{
    accept_stat_data, accepted_reply, auth_stat, auth_unix, fragment_header, msg_body,
    rejected_reply, reply_body, rpc_msg,
};
use nfs3_types::xdr_codec::{Opaque, Pack, Unpack};
use nfs3_types::{mount, portmap};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf, duplex,
};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{self, error::Elapsed};

use super::{
    DRAIN_TIMEOUT, MAX_IN_FLIGHT, PERMIT_TIMEOUT, WRITE_TIMEOUT, after_jukebox_reply, after_reply,
    process_socket,
};
use crate::context::RPCContext;
use crate::rpcwire::messages::{CompleteRpcMessage, MAX_REQUEST_SIZE};
use crate::transaction_tracker::TransactionTracker;
use crate::vfs::adapters::ReadOnlyAdapter;
use crate::vfs::handle::FileHandleConverter;
use crate::vfs::{DirEntryPlus, FileHandleU64, NextResult, NfsReadFileSystem, ReadDirPlusIterator};

#[derive(Default)]
struct Probe {
    started: AtomicUsize,
    started_event: Notify,
    release: Notify,
    finished: AtomicUsize,
    dropped: AtomicUsize,
    getattr: AtomicUsize,
    delivered: AtomicUsize,
    undelivered: AtomicUsize,
}

impl Probe {
    async fn wait_started(&self, count: usize) {
        while self.started.load(SeqCst) < count {
            self.started_event.notified().await;
        }
    }

    fn track_reply(self: &Arc<Self>, weight: usize, jukebox: bool) {
        let probe = self.clone();
        let track = move |sent| {
            let count = if sent {
                &probe.delivered
            } else {
                &probe.undelivered
            };
            count.fetch_add(weight, SeqCst);
        };
        let registered = if jukebox {
            after_jukebox_reply(track)
        } else {
            after_reply(track)
        };
        assert!(registered.is_ok());
    }
}

struct LookupGuard<'a>(&'a AtomicUsize);

impl Drop for LookupGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, SeqCst);
    }
}

struct Directory {
    probe: Arc<Probe>,
    index: usize,
    fail: bool,
}

impl ReadDirPlusIterator<FileHandleU64> for Directory {
    async fn next(&mut self) -> NextResult<DirEntryPlus<FileHandleU64>> {
        if self.index == 2 {
            return NextResult::Eof;
        }
        self.index += 1;
        self.probe.track_reply(self.index, false);
        if self.fail && self.index == 2 {
            return NextResult::Err(nfsstat3::NFS3ERR_IO);
        }
        let id = self.index as u64;
        NextResult::Ok(DirEntryPlus {
            fileid: id,
            name: b"file".as_slice().into(),
            cookie: id,
            name_attributes: Some(fattr3 {
                type_: nfs::ftype3::NF3REG,
                mode: 0o400,
                nlink: 1,
                uid: 42,
                gid: 42,
                size: id,
                used: id,
                rdev: nfs::specdata3::default(),
                fsid: 0,
                fileid: id,
                atime: nfs::nfstime3::default(),
                mtime: nfs::nfstime3::default(),
                ctime: nfs::nfstime3::default(),
            }),
            name_handle: None,
        })
    }
}

struct TestFs(Arc<Probe>);

impl NfsReadFileSystem for TestFs {
    type Handle = FileHandleU64;

    fn root_dir(&self) -> Self::Handle {
        1.into()
    }

    fn authorize(&self, auth: Option<&auth_unix>) -> bool {
        auth.is_none_or(|auth| auth.uid == 42)
    }

    async fn lookup(
        &self,
        _: &Self::Handle,
        name: &filename3<'_>,
    ) -> Result<Self::Handle, nfsstat3> {
        let _guard = LookupGuard(&self.0.dropped);
        self.0.started.fetch_add(1, SeqCst);
        self.0.started_event.notify_one();
        if name.0.as_ref() == b"wait" {
            self.0.release.notified().await;
        }
        if name.0.as_ref() == b"delivery" {
            self.0.track_reply(1, false);
        }
        if name.0.as_ref() == b"retry" {
            self.0.track_reply(1, false);
            self.0.track_reply(2, true);
            return Err(nfsstat3::NFS3ERR_JUKEBOX);
        }
        self.0.finished.fetch_add(1, SeqCst);
        Ok(2.into())
    }

    async fn getattr(&self, _: &Self::Handle) -> Result<fattr3, nfsstat3> {
        self.0.getattr.fetch_add(1, SeqCst);
        Err(nfsstat3::NFS3ERR_STALE)
    }

    async fn read(&self, _: &Self::Handle, _: u64, _: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        Err(nfsstat3::NFS3ERR_INVAL)
    }

    async fn readdirplus(
        &self,
        _: &Self::Handle,
        cookie: u64,
    ) -> Result<impl ReadDirPlusIterator<Self::Handle>, nfsstat3> {
        Ok(Directory {
            probe: self.0.clone(),
            index: 0,
            fail: cookie != 0,
        })
    }

    async fn readlink(&self, _: &Self::Handle) -> Result<nfspath3<'_>, nfsstat3> {
        Err(nfsstat3::NFS3ERR_INVAL)
    }
}

fn start(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
) -> (JoinHandle<anyhow::Result<()>>, Arc<Probe>, nfs_fh3) {
    let probe = Arc::new(Probe::default());
    let fs = ReadOnlyAdapter::new(TestFs(probe.clone()));
    let converter = FileHandleConverter::new();
    let root = converter.fh_to_nfs(&fs.root_dir());
    let context = RPCContext {
        local_port: 2049,
        client_addr: "test".into(),
        auth: auth_unix::default(),
        vfs: Arc::new(fs),
        mount_signal: None,
        export_name: Arc::new("/".into()),
        transaction_tracker: Arc::new(TransactionTracker::new(Duration::from_secs(60), 256, 2048)),
        file_handle_converter: converter,
    };
    (tokio::spawn(process_socket(stream, context)), probe, root)
}

fn call(
    xid: u32,
    program: (u32, u32, u32),
    cred: (u32, &[u8]),
    verf: (u32, &[u8]),
    args: &[u8],
) -> Vec<u8> {
    let mut body = Vec::new();
    for word in [xid, 0, 2, program.0, program.1, program.2, cred.0] {
        word.pack(&mut body).unwrap();
    }
    Opaque::borrowed(cred.1).pack(&mut body).unwrap();
    verf.0.pack(&mut body).unwrap();
    Opaque::borrowed(verf.1).pack(&mut body).unwrap();
    body.extend_from_slice(args);
    let mut frame = fragment_header::new(u32::try_from(body.len()).unwrap(), true)
        .into_xdr_buf()
        .to_vec();
    frame.extend(body);
    frame
}

fn nfs_call(xid: u32, proc: NFS_PROGRAM, args: &[u8]) -> Vec<u8> {
    call(
        xid,
        (nfs::PROGRAM, nfs::VERSION, proc as u32),
        (0, &[]),
        (0, &[]),
        args,
    )
}

fn xdr(value: &impl Pack) -> Vec<u8> {
    let mut bytes = Vec::new();
    value.pack(&mut bytes).unwrap();
    bytes
}

fn lookup(xid: u32, dir: &nfs_fh3, name: &[u8]) -> Vec<u8> {
    let args = LOOKUP3args {
        what: diropargs3 {
            dir: dir.clone(),
            name: name.into(),
        },
    };
    nfs_call(xid, NFS_PROGRAM::NFSPROC3_LOOKUP, &xdr(&args))
}

async fn reply(client: &mut DuplexStream) -> Vec<u8> {
    CompleteRpcMessage::recv(client)
        .await
        .unwrap()
        .unwrap()
        .into_inner()
}

fn accepted<'a>(mut data: &'a [u8], xid: u32, status: &accept_stat_data) -> &'a [u8] {
    let (rpc, _) = rpc_msg::unpack(&mut data).unwrap();
    assert_eq!(rpc.xid, xid);
    let msg_body::REPLY(reply_body::MSG_ACCEPTED(accepted_reply { reply_data, .. })) = rpc.body
    else {
        panic!("expected an accepted reply, got {rpc:?}");
    };
    assert_eq!(xdr(&reply_data), xdr(status));
    data
}

#[tokio::test(start_paused = true)]
async fn oversized_fragment_and_record_close_before_the_body() {
    let max = u32::try_from(MAX_REQUEST_SIZE).unwrap();
    for prefix in [false, true] {
        let (mut client, stream) = duplex(128);
        let (server, _, _) = start(stream);
        if prefix {
            client
                .write_all(&fragment_header::new(4, false).into_xdr_buf())
                .await
                .unwrap();
            client.write_all(&[0; 4]).await.unwrap();
        }
        let length = if prefix { max } else { max + 1 };
        client
            .write_all(&fragment_header::new(length, true).into_xdr_buf())
            .await
            .unwrap();
        let error = time::timeout(Duration::from_secs(1), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
    }
}

#[tokio::test]
async fn nfs_and_mount_reject_inner_lengths_greater_than_available_data() {
    let (mut client, stream) = duplex(512);
    let (server, probe, root) = start(stream);
    let mut write = xdr(&root);
    write.extend_from_slice(&[0; 16]);
    write.extend_from_slice(&u32::MAX.to_be_bytes());
    let mut second_name = xdr(&diropargs3 {
        dir: root.clone(),
        name: b"from".as_slice().into(),
    });
    second_name.extend(xdr(&root));
    second_name.extend_from_slice(&u32::MAX.to_be_bytes());
    let cases = [
        nfs_call(1, NFS_PROGRAM::NFSPROC3_GETATTR, &u32::MAX.to_be_bytes()),
        nfs_call(2, NFS_PROGRAM::NFSPROC3_WRITE, &write),
        nfs_call(3, NFS_PROGRAM::NFSPROC3_RENAME, &second_name),
        call(
            4,
            (
                mount::PROGRAM,
                mount::VERSION,
                mount::MOUNT_PROGRAM::MOUNTPROC3_MNT as u32,
            ),
            (0, &[]),
            (0, &[]),
            &8_u32.to_be_bytes(),
        ),
    ];
    for (xid, frame) in (1..).zip(cases) {
        client.write_all(&frame).await.unwrap();
        assert!(
            accepted(
                &reply(&mut client).await,
                xid,
                &accept_stat_data::GARBAGE_ARGS
            )
            .is_empty()
        );
    }
    assert_eq!(probe.getattr.load(SeqCst), 0);
    client.shutdown().await.unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn auth_errors_preserve_the_xid_and_connection() {
    let (mut client, stream) = duplex(1024);
    let (server, _, _) = start(stream);
    let program = (nfs::PROGRAM, nfs::VERSION, 0);
    let auth = auth_unix {
        machinename: Opaque::owned(vec![b'x'; 255]),
        uid: 42,
        gids: vec![1; 16],
        ..auth_unix::default()
    };
    let mut truncated = xdr(&auth);
    truncated.truncate(truncated.len() - 4);
    let too_many_groups = xdr(&auth_unix {
        gids: vec![1; 17],
        ..auth.clone()
    });
    let long_machine = xdr(&auth_unix {
        machinename: Opaque::owned(vec![b'x'; 256]),
        ..auth.clone()
    });
    let cases = [
        ((6, &[0; 400][..]), (0, &[][..]), auth_stat::AUTH_TOOWEAK),
        ((0, &[]), (6, &[0; 400]), auth_stat::AUTH_TOOWEAK),
        ((0, &[0; 401]), (0, &[]), auth_stat::AUTH_BADCRED),
        ((0, &[]), (0, &[0; 401]), auth_stat::AUTH_BADVERF),
        ((1, &truncated), (0, &[]), auth_stat::AUTH_BADCRED),
        ((1, &too_many_groups), (0, &[]), auth_stat::AUTH_BADCRED),
        ((1, &long_machine), (0, &[]), auth_stat::AUTH_BADCRED),
    ];
    for (xid, (cred, verf, expected)) in (1..).zip(cases) {
        client
            .write_all(&call(xid, program, cred, verf, &[]))
            .await
            .unwrap();
        let result = rpc_msg::unpack(&mut reply(&mut client).await.as_slice())
            .unwrap()
            .0;
        assert_eq!(result.xid, xid);
        assert!(matches!(result.body,
            msg_body::REPLY(reply_body::MSG_DENIED(rejected_reply::AUTH_ERROR(stat))) if stat == expected));
    }
    client
        .write_all(&call(8, program, (1, &xdr(&auth)), (0, &[]), &[]))
        .await
        .unwrap();
    accepted(&reply(&mut client).await, 8, &accept_stat_data::SUCCESS);
    client.shutdown().await.unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn read_only_mutations_decode_before_returning_rofs() {
    let (mut client, stream) = duplex(512);
    let (server, probe, root) = start(stream);
    let directory = || diropargs3 {
        dir: root.clone(),
        name: b"entry".as_slice().into(),
    };
    let create = xdr(&CREATE3args {
        where_: directory(),
        how: createhow3::UNCHECKED(sattr3::default()),
    });
    let link = xdr(&LINK3args {
        file: root.clone(),
        link: directory(),
    });
    let mknod = xdr(&MKNOD3args {
        where_: directory(),
        what: mknoddata3::NF3FIFO(sattr3::default()),
    });
    let cases = [
        (NFS_PROGRAM::NFSPROC3_CREATE, create),
        (NFS_PROGRAM::NFSPROC3_LINK, link),
        (NFS_PROGRAM::NFSPROC3_MKNOD, mknod),
    ];
    for (xid, (proc, data)) in (1..).step_by(2).zip(cases) {
        client
            .write_all(&nfs_call(xid, proc, &data[..data.len() - 1]))
            .await
            .unwrap();
        accepted(
            &reply(&mut client).await,
            xid,
            &accept_stat_data::GARBAGE_ARGS,
        );
        client
            .write_all(&nfs_call(xid + 1, proc, &data))
            .await
            .unwrap();
        let response = reply(&mut client).await;
        let mut body = accepted(&response, xid + 1, &accept_stat_data::SUCCESS);
        assert_eq!(
            nfsstat3::unpack(&mut body).unwrap().0,
            nfsstat3::NFS3ERR_ROFS
        );
    }
    assert_eq!(probe.getattr.load(SeqCst), 0);
    client.shutdown().await.unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn file_handle_limits_apply_to_both_mutation_handles() {
    let (mut client, stream) = duplex(512);
    let (server, _, root) = start(stream);
    for (xid, (proc, length, second)) in (1..).zip(
        [NFS_PROGRAM::NFSPROC3_LINK, NFS_PROGRAM::NFSPROC3_RENAME]
            .into_iter()
            .flat_map(|proc| {
                [(64, false), (64, true), (65, false), (65, true)]
                    .map(|(len, second)| (proc, len, second))
            }),
    ) {
        let handle = nfs_fh3 {
            data: Opaque::owned(vec![0; length]),
        };
        let directory = |dir: nfs_fh3| diropargs3 {
            dir,
            name: b"entry".as_slice().into(),
        };
        let (first, last) = if second {
            (root.clone(), handle)
        } else {
            (handle, root.clone())
        };
        let args = if proc == NFS_PROGRAM::NFSPROC3_LINK {
            xdr(&LINK3args {
                file: first,
                link: directory(last),
            })
        } else {
            xdr(&nfs::RENAME3args {
                from: directory(first),
                to: directory(last),
            })
        };
        client.write_all(&nfs_call(xid, proc, &args)).await.unwrap();
        let response = reply(&mut client).await;
        if length == 64 {
            let mut body = accepted(&response, xid, &accept_stat_data::SUCCESS);
            assert_eq!(
                nfsstat3::unpack(&mut body).unwrap().0,
                nfsstat3::NFS3ERR_ROFS
            );
        } else {
            accepted(&response, xid, &accept_stat_data::GARBAGE_ARGS);
        }
    }
    client.shutdown().await.unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn access_reports_stale_and_readlink_skips_attributes_on_error() {
    let (mut client, stream) = duplex(512);
    let (server, probe, root) = start(stream);
    let access = xdr(&ACCESS3args {
        object: root.clone(),
        access: ACCESS3_READ,
    });
    client
        .write_all(&nfs_call(1, NFS_PROGRAM::NFSPROC3_ACCESS, &access))
        .await
        .unwrap();
    let response = reply(&mut client).await;
    let mut body = accepted(&response, 1, &accept_stat_data::SUCCESS);
    assert!(matches!(ACCESS3res::unpack(&mut body).unwrap().0,
        ACCESS3res::Err((nfsstat3::NFS3ERR_STALE, failure)) if failure.obj_attributes.is_none()));
    assert_eq!(probe.getattr.load(SeqCst), 1);

    let readlink = xdr(&READLINK3args { symlink: root });
    client
        .write_all(&nfs_call(2, NFS_PROGRAM::NFSPROC3_READLINK, &readlink))
        .await
        .unwrap();
    let response = reply(&mut client).await;
    let mut body = accepted(&response, 2, &accept_stat_data::SUCCESS);
    assert!(matches!(READLINK3res::unpack(&mut body).unwrap().0,
        READLINK3res::Err((nfsstat3::NFS3ERR_INVAL, failure)) if failure.symlink_attributes.is_none()));
    assert_eq!(probe.getattr.load(SeqCst), 1);
    client.shutdown().await.unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn read_eof_drains_already_received_requests() {
    let (mut client, stream) = duplex(512);
    let (server, probe, root) = start(stream);
    client.write_all(&lookup(1, &root, b"wait")).await.unwrap();
    probe.wait_started(1).await;
    client
        .write_all(&nfs_call(2, NFS_PROGRAM::NFSPROC3_NULL, &[]))
        .await
        .unwrap();
    client.write_all(&[0x80, 0]).await.unwrap(); // A partial trailing record is discarded.
    client.shutdown().await.unwrap();
    accepted(&reply(&mut client).await, 2, &accept_stat_data::SUCCESS);
    probe.release.notify_one();
    accepted(&reply(&mut client).await, 1, &accept_stat_data::SUCCESS);
    server.await.unwrap().unwrap();
    assert_eq!(probe.finished.load(SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn drain_deadline_drops_pending_requests() {
    let (mut client, stream) = duplex(512);
    let (server, probe, root) = start(stream);
    client.write_all(&lookup(1, &root, b"wait")).await.unwrap();
    probe.wait_started(1).await;
    client.shutdown().await.unwrap();
    let before = time::Instant::now();
    assert!(server.await.unwrap().unwrap_err().is::<Elapsed>());
    assert_eq!(before.elapsed(), DRAIN_TIMEOUT);
    assert_eq!(probe.dropped.load(SeqCst), 1);
    assert_eq!(probe.finished.load(SeqCst), 0);
}

#[tokio::test]
async fn cancelling_serve_drops_pending_requests() {
    let (mut client, stream) = duplex(512);
    let (server, probe, root) = start(stream);
    client.write_all(&lookup(1, &root, b"wait")).await.unwrap();
    probe.wait_started(1).await;
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    assert_eq!(probe.dropped.load(SeqCst), 1);
    assert_eq!(probe.finished.load(SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn permit_deadline_drops_handlers_when_a_buffered_request_hides_eof() {
    let (mut client, stream) = duplex(4096);
    let (server, probe, root) = start(stream);
    let end = u32::try_from(MAX_IN_FLIGHT + 1).unwrap();
    let frames: Vec<_> = (1..=end)
        .flat_map(|xid| lookup(xid, &root, b"wait"))
        .collect();
    client.write_all(&frames).await.unwrap();
    client.shutdown().await.unwrap();
    probe.wait_started(MAX_IN_FLIGHT).await;
    let before = time::Instant::now();
    assert!(server.await.unwrap().unwrap_err().is::<Elapsed>());
    assert_eq!(before.elapsed(), PERMIT_TIMEOUT);
    assert_eq!(probe.dropped.load(SeqCst), MAX_IN_FLIGHT);
    assert_eq!(probe.finished.load(SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn reply_hook_runs_after_the_frame_is_written_or_dropped() {
    for send in [true, false] {
        let (mut client, stream) = duplex(1);
        let (server, probe, root) = start(stream);
        client
            .write_all(&lookup(1, &root, b"delivery"))
            .await
            .unwrap();
        let first = [client.read_u8().await.unwrap()];
        assert_eq!(probe.delivered.load(SeqCst), 0);
        assert_eq!(probe.undelivered.load(SeqCst), 0);
        if send {
            let mut reader = first.as_slice().chain(&mut client);
            let reply = CompleteRpcMessage::recv(&mut reader)
                .await
                .unwrap()
                .unwrap();
            accepted(&reply.into_inner(), 1, &accept_stat_data::SUCCESS);
            client.shutdown().await.unwrap();
            server.await.unwrap().unwrap();
        } else {
            drop(client);
            assert!(server.await.unwrap().is_err());
        }
        assert_eq!(probe.delivered.load(SeqCst), usize::from(send));
        assert_eq!(probe.undelivered.load(SeqCst), usize::from(!send));
    }
}

#[tokio::test]
async fn readdir_hooks_only_deliver_attributes_in_a_successful_page() {
    for (cookie, dircount, status, counts) in [
        (0, 28, nfsstat3::NFS3_OK, (1, 2)),
        (0, 0, nfsstat3::NFS3ERR_TOOSMALL, (0, 1)),
        (1, 1000, nfsstat3::NFS3ERR_IO, (0, 3)),
    ] {
        let (mut client, stream) = duplex(1024);
        let (server, probe, root) = start(stream);
        let args = READDIRPLUS3args {
            dir: root,
            cookie,
            cookieverf: cookieverf3([0; 8]),
            dircount,
            maxcount: 1024,
        };
        client
            .write_all(&nfs_call(1, NFS_PROGRAM::NFSPROC3_READDIRPLUS, &xdr(&args)))
            .await
            .unwrap();
        let response = reply(&mut client).await;
        let mut body = accepted(&response, 1, &accept_stat_data::SUCCESS);
        match READDIRPLUS3res::unpack(&mut body).unwrap().0 {
            nfs::Nfs3Result::Ok(page) => {
                assert_eq!(status, nfsstat3::NFS3_OK);
                assert_eq!(page.reply.entries.0.len(), 1);
                assert_eq!(page.reply.entries.0[0].cookie, 1);
                assert!(matches!(
                    &page.reply.entries.0[0].name_attributes,
                    nfs::post_op_attr::Some(attr) if attr.size == 1
                ));
                assert!(!page.reply.eof);
            }
            nfs::Nfs3Result::Err((error, _)) => assert_eq!(error, status),
        }
        client.shutdown().await.unwrap();
        server.await.unwrap().unwrap();
        assert_eq!(
            (probe.delivered.load(SeqCst), probe.undelivered.load(SeqCst)),
            counts
        );
    }

    let (mut client, stream) = duplex(1024);
    let (server, probe, root) = start(stream);
    let args = READDIR3args {
        dir: root,
        cookie: 0,
        cookieverf: cookieverf3([0; 8]),
        count: 1024,
    };
    client
        .write_all(&nfs_call(1, NFS_PROGRAM::NFSPROC3_READDIR, &xdr(&args)))
        .await
        .unwrap();
    let response = reply(&mut client).await;
    let mut body = accepted(&response, 1, &accept_stat_data::SUCCESS);
    assert_eq!(
        READDIR3res::unpack(&mut body)
            .unwrap()
            .0
            .unwrap()
            .reply
            .entries
            .0
            .len(),
        2
    );
    client.shutdown().await.unwrap();
    server.await.unwrap().unwrap();
    assert_eq!(probe.delivered.load(SeqCst), 0);
    assert_eq!(probe.undelivered.load(SeqCst), 3);
}

#[tokio::test]
async fn jukebox_only_delivers_its_retry_hook() {
    let (mut client, stream) = duplex(1024);
    let (server, probe, root) = start(stream);
    client.write_all(&lookup(1, &root, b"retry")).await.unwrap();
    let response = reply(&mut client).await;
    let mut body = accepted(&response, 1, &accept_stat_data::SUCCESS);
    assert_eq!(
        nfsstat3::unpack(&mut body).unwrap().0,
        nfsstat3::NFS3ERR_JUKEBOX
    );
    client.shutdown().await.unwrap();
    server.await.unwrap().unwrap();
    assert_eq!(probe.delivered.load(SeqCst), 2);
    assert_eq!(probe.undelivered.load(SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn stalled_writer_holds_permits_and_times_out() {
    let (mut client, stream) = duplex(1);
    let (server, probe, root) = start(stream);
    let end = u32::try_from(MAX_IN_FLIGHT + 3).unwrap();
    let frames: Vec<_> = (1..=end)
        .flat_map(|xid| lookup(xid, &root, b"delivery"))
        .collect();
    let sender = tokio::spawn(async move { client.write_all(&frames).await });
    probe.wait_started(MAX_IN_FLIGHT).await;
    time::sleep(WRITE_TIMEOUT / 2).await;
    assert_eq!(probe.started.load(SeqCst), MAX_IN_FLIGHT);
    assert!(server.await.unwrap().unwrap_err().is::<Elapsed>());
    assert_eq!(probe.started.load(SeqCst), MAX_IN_FLIGHT);
    assert_eq!(probe.delivered.load(SeqCst), 0);
    assert_eq!(probe.undelivered.load(SeqCst), MAX_IN_FLIGHT);
    assert!(sender.await.unwrap().is_err());
}

struct PartialWrite {
    stream: DuplexStream,
    polls: Arc<AtomicUsize>,
}

impl AsyncRead for PartialWrite {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for PartialWrite {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.polls.load(SeqCst) == 0 {
            let written = ready!(Pin::new(&mut self.stream).poll_write(cx, &bytes[..1]))?;
            self.polls.fetch_add(1, SeqCst);
            Poll::Ready(Ok(written))
        } else {
            self.polls.fetch_add(1, SeqCst);
            Poll::Ready(Err(ErrorKind::BrokenPipe.into()))
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn partial_write_error_closes_without_writing_the_next_frame() {
    let (mut client, stream) = duplex(512);
    let polls = Arc::new(AtomicUsize::new(0));
    let (server, probe, root) = start(PartialWrite {
        stream,
        polls: polls.clone(),
    });
    client.write_all(&lookup(1, &root, b"wait")).await.unwrap();
    probe.wait_started(1).await;
    let null = (portmap::PROGRAM, portmap::VERSION, 0);
    let frames: Vec<_> = (2..4)
        .flat_map(|xid| call(xid, null, (0, &[]), (0, &[]), &[]))
        .collect();
    client.write_all(&frames).await.unwrap();
    let error = server.await.unwrap().unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        ErrorKind::BrokenPipe
    );
    let mut wire = Vec::new();
    client.read_to_end(&mut wire).await.unwrap();
    assert_eq!(wire, [0x80]);
    assert_eq!(polls.load(SeqCst), 2);
    assert_eq!(probe.dropped.load(SeqCst), 1);
    assert_eq!(probe.finished.load(SeqCst), 0);
}
