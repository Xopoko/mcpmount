// Modified in mcpmount, from nfs3_server.
use std::time::Instant;

use messages::{CallHeader, CompleteRpcMessage, HandleResult, IncomingRpcMessage};
use nfs3_types::rpc::{RPC_VERSION_2, accept_stat_data, auth_stat, fragment_header};
use nfs3_types::xdr_codec::{Pack, Unpack};
use nfs3_types::{nfs3 as nfs, portmap};
use tokio::io::AsyncWriteExt;
use tracing::{error, info, trace, warn};

use crate::context::RPCContext;
use crate::transaction_tracker::{self, TransactionError, TransactionLock};
use crate::vfs::NfsFileSystem;
use crate::{mount_handlers, nfs_handlers, portmap_handlers};

pub mod messages;

// Information from RFC 5531
// https://datatracker.ietf.org/doc/html/rfc5531

const NFS_ACL_PROGRAM: u32 = 100_227;
const NFS_ID_MAP_PROGRAM: u32 = 100_270;
const NFS_METADATA_PROGRAM: u32 = 200_024;

pub async fn handle_rpc_message<T>(
    mut context: RPCContext<T>,
    message: CompleteRpcMessage,
) -> anyhow::Result<HandleResult>
where
    T: NfsFileSystem,
{
    let mut message = IncomingRpcMessage::try_from(message)?;
    let xid = message.xid();

    if message.body().rpcvers != RPC_VERSION_2 {
        warn!(
            "Invalid RPC version {} != {RPC_VERSION_2}",
            message.body().rpcvers
        );
        return message.into_rpc_mismatch();
    }

    let auth = match message.take_auth() {
        Ok(auth) => auth,
        Err(stat) => return message.into_auth_error(stat),
    };
    let call = message.body();
    let prog = call.prog;
    if prog != portmap::PROGRAM && !context.vfs.authorize(auth.as_ref()) {
        warn!("refusing RPC call from {}", context.client_addr);
        return message.into_auth_error(auth_stat::AUTH_TOOWEAK);
    }
    if let Some(auth) = auth {
        context.auth = auth;
    }

    let transaction = lock_transaction(
        &context.transaction_tracker,
        &context.client_addr,
        xid,
        call,
    );
    if let Err(msg) = transaction {
        match msg {
            Some(err) => return message.into_error_reply(err),
            None => {
                // This is a retransmission, so we don't need to do anything
                return Ok(HandleResult::NoReply);
            }
        }
    }

    match prog {
        portmap::PROGRAM => portmap_handlers::handle_portmap(context, message).await,
        nfs3_types::mount::PROGRAM => mount_handlers::handle_mount(context, message).await,
        nfs::PROGRAM => nfs_handlers::handle_nfs(context, message).await,
        NFS_ACL_PROGRAM | NFS_ID_MAP_PROGRAM | NFS_METADATA_PROGRAM => {
            trace!("ignoring NFS_ACL packet");
            message.into_error_reply(accept_stat_data::PROG_UNAVAIL)
        }
        _ => {
            warn!("Unknown RPC Program number {prog} != {}", nfs::PROGRAM);
            message.into_error_reply(accept_stat_data::PROG_UNAVAIL)
        }
    }
}

/// Handles the RPC message and returns a result. The handler is an async function
pub async fn handle<I, O, T>(
    context: RPCContext<T>,
    message: IncomingRpcMessage,
    handler: impl AsyncFnOnce(RPCContext<T>, u32, I) -> O,
) -> anyhow::Result<HandleResult>
where
    I: Unpack,
    O: Pack + Send + 'static,
    T: NfsFileSystem,
{
    let args = match decode_arguments(message.arguments()) {
        Ok(args) => args,
        Err(stat) => return message.into_error_reply(stat),
    };
    let result = handler(context, message.xid(), args).await;
    message.into_success_reply(&result)
}

pub fn decode_arguments<I: Unpack>(mut input: &[u8]) -> Result<I, accept_stat_data> {
    let (args, _) = match I::unpack(&mut input) {
        Ok(ok) => ok,
        Err(err) => {
            error!("Failed to unpack message: {err}");
            return Err(accept_stat_data::GARBAGE_ARGS);
        }
    };
    if !input.is_empty() {
        error!("Unpacked message size does not match expected size");
        return Err(accept_stat_data::GARBAGE_ARGS);
    }
    Ok(args)
}

fn lock_transaction(
    transaction_tracker: &transaction_tracker::TransactionTracker,
    client_addr: &str,
    xid: u32,
    call: &CallHeader,
) -> Result<TransactionLock, Option<accept_stat_data>> {
    let transaction = transaction_tracker.start_transaction(client_addr, xid, Instant::now());

    match transaction {
        Ok(lock) => Ok(lock),
        Err(TransactionError::AlreadyExists) => {
            info!(
                "Retransmission detected, xid: {xid}, client_addr: {client_addr}, call: {call:?}",
            );
            Err(None)
        }
        Err(TransactionError::TooManyRequests) => {
            warn!("Too many requests, xid: {xid}, client_addr: {client_addr}, call: {call:?}",);

            Err(Some(accept_stat_data::SYSTEM_ERR))
        }
    }
}

pub async fn write_fragment<IO: tokio::io::AsyncWrite + Unpin>(
    socket: &mut IO,
    buf: CompleteRpcMessage,
) -> Result<(), anyhow::Error> {
    let buf = buf.into_inner();
    let fragment_header = fragment_header::new(u32::try_from(buf.len())?, true);
    let header_buf = fragment_header.into_xdr_buf();
    socket.write_all(&header_buf).await?;
    trace!("Writing fragment length: {}", buf.len());
    socket.write_all(&buf).await?;
    socket.flush().await?;
    Ok(())
}
