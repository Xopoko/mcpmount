// Modified in mcpmount, from nfs3_server.
use std::cell::RefCell;
use std::future::poll_fn;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use nfs3_types::nfs3::nfsstat3;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::timeout;
use tracing::{debug, info};

use crate::context::RPCContext;
use crate::rpcwire::messages::{CompleteRpcMessage, HandleResult};
use crate::rpcwire::{handle_rpc_message, write_fragment};
use crate::transaction_tracker::{Cleaner, TransactionTracker};
use crate::vfs::adapters::ReadOnlyAdapter;
use crate::vfs::{NfsFileSystem, NfsReadFileSystem};

/// A NFS Tcp Connection Handler
pub struct NFSTcpListener<T: NfsFileSystem + 'static> {
    listener: TcpListener,
    port: u16,
    arcfs: Arc<T>,
    mount_signal: Option<mpsc::Sender<bool>>,
    export_name: Arc<String>,
    transaction_tracker: Arc<TransactionTracker>,
    file_handle_converter: crate::vfs::handle::FileHandleConverter,
    stop_notify: Arc<tokio::sync::Notify>,
}

impl<T: NfsFileSystem + 'static> Drop for NFSTcpListener<T> {
    fn drop(&mut self) {
        self.stop_notify.notify_waiters();
    }
}

#[must_use]
pub fn generate_host_ip(hostnum: u16) -> String {
    format!(
        "127.88.{}.{}",
        ((hostnum >> 8) & 0xFF) as u8,
        (hostnum & 0xFF) as u8
    )
}

const MAX_IN_FLIGHT: usize = 16;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const PERMIT_TIMEOUT: Duration = Duration::from_secs(30);

type DeliveryHook = Box<dyn FnOnce(bool) + Send>;

struct ReplyHook {
    status: Option<nfsstat3>,
    callback: Option<DeliveryHook>,
}

impl ReplyHook {
    fn finish(mut self) {
        if let Some(hook) = self.callback.take() {
            hook(true);
        }
    }
}

impl Drop for ReplyHook {
    fn drop(&mut self) {
        if let Some(hook) = self.callback.take() {
            hook(false);
        }
    }
}

tokio::task_local! {
    static REPLY_HOOKS: RefCell<Vec<ReplyHook>>;
}

/// Runs a callback after the current successful reply is sent, or with `false`
/// if it is dropped or replaced by an error. Outside RPC handling, returns it.
pub fn after_reply(hook: impl FnOnce(bool) + Send + 'static) -> Result<(), DeliveryHook> {
    register_reply_hook(None, hook)
}

/// Tracks delivery of an NFS JUKEBOX reply, which tells the client when to retry.
/// The callback receives `false` if that reply is dropped or has another status.
pub fn after_jukebox_reply(hook: impl FnOnce(bool) + Send + 'static) -> Result<(), DeliveryHook> {
    register_reply_hook(Some(nfsstat3::NFS3ERR_JUKEBOX), hook)
}

fn register_reply_hook(
    status: Option<nfsstat3>,
    hook: impl FnOnce(bool) + Send + 'static,
) -> Result<(), DeliveryHook> {
    let mut hook: Option<DeliveryHook> = Some(Box::new(hook));
    let _ = REPLY_HOOKS.try_with(|hooks| {
        hooks.borrow_mut().push(ReplyHook {
            status,
            callback: hook.take(),
        });
    });
    hook.map_or(Ok(()), Err)
}

pub(crate) fn reply_hook_mark() -> usize {
    REPLY_HOOKS
        .try_with(|hooks| hooks.borrow().len())
        .unwrap_or_default()
}

pub(crate) fn release_reply_hooks(mark: usize) {
    drop(REPLY_HOOKS.try_with(|hooks| hooks.borrow_mut().split_off(mark)));
}

pub(crate) fn keep_reply_hooks(status: Option<nfsstat3>) {
    drop(REPLY_HOOKS.try_with(|hooks| {
        hooks
            .borrow_mut()
            .extract_if(.., |hook| hook.status != status)
            .collect::<Vec<_>>()
    }));
}

type Reply = (CompleteRpcMessage, OwnedSemaphorePermit, Vec<ReplyHook>);

/// Processes an established socket. Every handler is polled inside this future,
/// so dropping it also drops any request still reading, executing, or writing.
pub(crate) async fn process_socket<IO, T>(
    socket: IO,
    context: RPCContext<T>,
) -> Result<(), anyhow::Error>
where
    IO: AsyncRead + AsyncWrite + Unpin,
    T: NfsFileSystem + 'static,
{
    let (reader, writer) = tokio::io::split(socket);
    let permits = Arc::new(Semaphore::new(MAX_IN_FLIGHT));
    let (send, receive) = mpsc::channel(MAX_IN_FLIGHT);
    let read_eof = Arc::new(Notify::new());
    let request_eof = read_eof.clone();
    let serve = async move {
        tokio::try_join!(
            write_replies(writer, receive),
            run_requests(reader, context, permits, send, request_eof),
        )?;
        Ok(())
    };
    tokio::pin!(serve);
    tokio::select! {
        result = &mut serve => result,
        () = read_eof.notified_owned() => timeout(DRAIN_TIMEOUT, &mut serve).await?,
    }
}

async fn run_requests<T: NfsFileSystem + 'static>(
    mut reader: impl AsyncRead + Unpin,
    context: RPCContext<T>,
    permits: Arc<Semaphore>,
    replies: mpsc::Sender<Reply>,
    read_eof: Arc<Notify>,
) -> anyhow::Result<()> {
    let mut handlers = Vec::new();
    loop {
        // Keep one read in progress even while all permits are held so EOF or
        // a socket error can be noticed when there are no more queued requests.
        let next = {
            let reader = &mut reader;
            let permits = permits.clone();
            async move {
                let Some(frame) = CompleteRpcMessage::recv(reader).await? else {
                    return Ok::<_, anyhow::Error>(None);
                };
                let permit = timeout(PERMIT_TIMEOUT, permits.acquire_owned())
                    .await?
                    .expect("connection semaphore is open");
                Ok(Some((frame, permit)))
            }
        };
        tokio::pin!(next);
        let frame = loop {
            tokio::select! {
                result = &mut next => break result?,
                result = poll_fn(|cx| poll_handler(&mut handlers, cx)), if !handlers.is_empty() => {
                    result?;
                }
            }
        };
        let Some((frame, permit)) = frame else {
            read_eof.notify_one();
            break;
        };
        let context = context.clone();
        let replies = replies.clone();
        handlers.push(Box::pin(REPLY_HOOKS.scope(
            RefCell::default(),
            async move {
                if let HandleResult::Reply(reply) = handle_rpc_message(context, frame).await? {
                    let hooks = REPLY_HOOKS.with(RefCell::take);
                    // Every queued reply owns a permit, so the queue has room for this one.
                    replies
                        .try_send((reply, permit, hooks))
                        .map_err(|_| anyhow::anyhow!("RPC reply queue unavailable"))?;
                }
                Ok::<_, anyhow::Error>(())
            },
        )));
    }
    while !handlers.is_empty() {
        poll_fn(|cx| poll_handler(&mut handlers, cx)).await?;
    }
    Ok(())
}

fn poll_handler<F: Future>(
    handlers: &mut Vec<Pin<Box<F>>>,
    cx: &mut Context<'_>,
) -> Poll<F::Output> {
    for (index, handler) in handlers.iter_mut().enumerate() {
        if let Poll::Ready(result) = handler.as_mut().poll(cx) {
            drop(handlers.swap_remove(index));
            return Poll::Ready(result);
        }
    }
    Poll::Pending
}

async fn write_replies(
    mut writer: impl AsyncWrite + Unpin,
    mut replies: mpsc::Receiver<Reply>,
) -> anyhow::Result<()> {
    while let Some((reply, _permit, hooks)) = replies.recv().await {
        timeout(WRITE_TIMEOUT, write_fragment(&mut writer, reply)).await??;
        for hook in hooks {
            hook.finish();
        }
    }
    Ok(())
}

pub trait NFSTcp: Send + Sync {
    /// Gets the true listening port. Useful if the bound port number is 0
    fn get_listen_port(&self) -> u16;

    /// Gets the true listening IP. Useful on windows when the IP may be random
    fn get_listen_ip(&self) -> IpAddr;

    /// Sets a mount listener. A "true" signal will be sent on a mount
    /// and a "false" will be sent on an unmount
    fn set_mount_listener(&mut self, signal: mpsc::Sender<bool>);

    /// Loops forever and never returns handling all incoming connections.
    fn handle_forever(&self) -> impl Future<Output = io::Result<()>> + Send;
}

impl<RO> NFSTcpListener<ReadOnlyAdapter<RO>>
where
    RO: NfsReadFileSystem + 'static,
{
    /// Create a new `NFSTcpListener` with a read-only file system.
    ///
    /// It binds to a ipstr of the form [ip address]:port. For instance,
    /// "127.0.0.1:12000". `fs` is an instance of an implementation
    /// of [`NfsReadFileSystem`].
    pub async fn bind_ro(ipstr: &str, fs: RO) -> io::Result<Self> {
        Self::bind(ipstr, ReadOnlyAdapter::new(fs)).await
    }
}

impl<T: NfsFileSystem + 'static> NFSTcpListener<T> {
    /// Create a new `NFSTcpListener`.
    ///
    /// It binds to a ipstr of the form [ip address]:port. For instance,
    /// "127.0.0.1:12000". `fs` is an instance of an implementation
    /// of [`NfsFileSystem`].
    pub async fn bind(ipstr: &str, fs: T) -> io::Result<Self> {
        Self::bind_inner(ipstr, fs, None).await
    }

    /// Create a new `NFSTcpListener` with a specific generation number.
    ///
    /// The generation number is embedded in file handles and used to detect
    /// stale handles from previous server instances. When multiple NFS server
    /// instances share the same generation number, file handles remain valid
    /// across all instances (e.g. behind a load balancer).
    pub async fn bind_with_generation(
        ipstr: &str,
        fs: T,
        generation_number: u64,
    ) -> io::Result<Self> {
        Self::bind_inner(ipstr, fs, Some(generation_number)).await
    }

    async fn bind_inner(ipstr: &str, fs: T, generation_number: Option<u64>) -> io::Result<Self> {
        let (ip, port) = ipstr.split_once(':').ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "IP Address must be of form ip:port",
            )
        })?;
        let port = port.parse::<u16>().map_err(|_| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "Port not in range 0..=65535",
            )
        })?;

        let arcfs: Arc<T> = Arc::new(fs);

        if ip == "auto" {
            let mut num_tries_left = 32;

            for try_ip in 1u16.. {
                let ip = generate_host_ip(try_ip);

                let result = Self::bind_internal(&ip, port, arcfs.clone(), generation_number).await;

                match result {
                    Err(_) => {
                        if num_tries_left == 0 {
                            return result;
                        }
                        num_tries_left -= 1;
                    }
                    Ok(_) => {
                        return result;
                    }
                }
            }
            unreachable!(); // Does not detect automatically that loop above never terminates.
        } else {
            // Otherwise, try this.
            Self::bind_internal(ip, port, arcfs, generation_number).await
        }
    }

    async fn bind_internal(
        ip: &str,
        port: u16,
        arcfs: Arc<T>,
        generation_number: Option<u64>,
    ) -> io::Result<Self> {
        let ipstr = format!("{ip}:{port}");
        let listener = TcpListener::bind(&ipstr).await?;
        info!("Listening on {:?}", &ipstr);

        let port = match listener.local_addr().expect("failed to get local address") {
            SocketAddr::V4(s) => s.port(),
            SocketAddr::V6(s) => s.port(),
        };

        let file_handle_converter = generation_number.map_or_else(
            crate::vfs::handle::FileHandleConverter::new,
            crate::vfs::handle::FileHandleConverter::with_generation_number,
        );

        Ok(Self {
            listener,
            port,
            arcfs,
            mount_signal: None,
            export_name: Arc::from("/".to_string()),
            transaction_tracker: Self::new_transaction_tracker(),
            stop_notify: Arc::new(tokio::sync::Notify::new()),
            file_handle_converter,
        })
    }

    fn new_transaction_tracker() -> Arc<TransactionTracker> {
        const TRANSACTION_LIFETIME: Duration = Duration::from_secs(60);
        const MAX_ACTIVE_TRANSACTIONS: u16 = 256;
        const TRANSACTION_TRIM_THRESHOLD: usize = 2048;

        Arc::new(TransactionTracker::new(
            TRANSACTION_LIFETIME,
            MAX_ACTIVE_TRANSACTIONS,
            TRANSACTION_TRIM_THRESHOLD,
        ))
    }

    /// Sets an optional NFS export name.
    ///
    /// - `export_name`: The desired export name without slashes.
    ///
    /// Example: Name `foo` results in the export path `/foo`.
    /// Default path is `/` if not set.
    pub fn with_export_name<S: AsRef<str>>(&mut self, export_name: S) {
        self.export_name = Arc::new(format!(
            "/{}",
            export_name
                .as_ref()
                .trim_end_matches('/')
                .trim_start_matches('/')
        ));
    }
}

impl<T: NfsFileSystem + 'static> NFSTcp for NFSTcpListener<T> {
    /// Gets the true listening port. Useful if the bound port number is 0
    fn get_listen_port(&self) -> u16 {
        let addr = self
            .listener
            .local_addr()
            .expect("failed to get local address");
        addr.port()
    }

    fn get_listen_ip(&self) -> IpAddr {
        let addr = self
            .listener
            .local_addr()
            .expect("failed to get local address");
        addr.ip()
    }

    /// Sets a mount listener. A "true" signal will be sent on a mount
    /// and a "false" will be sent on an unmount
    fn set_mount_listener(&mut self, signal: mpsc::Sender<bool>) {
        self.mount_signal = Some(signal);
    }

    /// Loops forever and never returns handling all incoming connections.
    async fn handle_forever(&self) -> io::Result<()> {
        let cleaner_future = Cleaner::new(
            self.transaction_tracker.clone(),
            Duration::from_secs(10),
            Arc::clone(&self.stop_notify),
        )
        .run();
        tokio::spawn(cleaner_future);

        loop {
            let (socket, _) = self.listener.accept().await?;
            let context = RPCContext {
                local_port: self.port,
                client_addr: socket
                    .peer_addr()
                    .expect("failed to get peer address")
                    .to_string(),
                auth: nfs3_types::rpc::auth_unix::default(),
                vfs: self.arcfs.clone(),
                mount_signal: self.mount_signal.clone(),
                export_name: self.export_name.clone(),
                transaction_tracker: self.transaction_tracker.clone(),
                file_handle_converter: self.file_handle_converter,
            };
            info!("Accepting connection from {}", context.client_addr);
            debug!("Accepting socket {:?} {:?}", socket, context);
            tokio::spawn(async move {
                let _ = socket.set_nodelay(true);
                let _ = process_socket(socket, context).await;
            });
        }
    }
}

#[cfg(test)]
mod tests;
