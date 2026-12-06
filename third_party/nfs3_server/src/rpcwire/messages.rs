// Modified in mcpmount, from nfs3_server.
use std::io::{self, ErrorKind};

use anyhow::{bail, ensure};
use nfs3_types::rpc::{
    RPC_VERSION_2, accept_stat_data, accepted_reply, auth_flavor, auth_stat, auth_unix,
    fragment_header, msg_body, opaque_auth, rejected_reply, reply_body, rpc_msg,
};
use nfs3_types::xdr_codec::{Opaque, Pack, Unpack, Void};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::units::{KIBIBYTE, MEBIBYTE};

pub const MAX_REQUEST_SIZE: usize = 2048 * KIBIBYTE as usize;
pub const MAX_REPLY_SIZE: u32 = 2 * MEBIBYTE;
const MAX_AUTH_BODY: usize = 400;
const MAX_MACHINE_NAME: usize = 255;
const MAX_GIDS: usize = 16;

#[derive(Debug)]
pub struct CompleteRpcMessage(Vec<u8>);

impl CompleteRpcMessage {
    pub async fn recv(input: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Self>> {
        match Self::read_record(input).await {
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(None),
            result => result.map(Some),
        }
    }

    async fn read_record(input: &mut (impl AsyncRead + Unpin)) -> io::Result<Self> {
        let mut data = Vec::new();
        loop {
            let mut marker = [0; 4];
            input.read_exact(&mut marker).await?;
            let header: fragment_header = marker.into();
            read_fragment(input, &mut data, header.fragment_length() as usize).await?;
            if header.eof() {
                return Ok(Self(data));
            }
        }
    }

    pub fn into_inner(self) -> Vec<u8> {
        self.0
    }
}

async fn read_fragment(
    input: &mut (impl AsyncRead + Unpin),
    data: &mut Vec<u8>,
    length: usize,
) -> io::Result<()> {
    let start = data.len();
    let end = start
        .checked_add(length)
        .filter(|&size| size <= MAX_REQUEST_SIZE)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "RPC record exceeds size limit"))?;
    if end > data.capacity() {
        let capacity = end.max(data.capacity() * 2).min(MAX_REQUEST_SIZE);
        data.reserve_exact(capacity - start);
    }
    data.resize(end, 0);
    input.read_exact(&mut data[start..]).await?;
    Ok(())
}

#[derive(Debug)]
pub struct CallHeader {
    pub rpcvers: u32,
    pub prog: u32,
    pub vers: u32,
    pub proc: u32,
}

pub struct IncomingRpcMessage {
    xid: u32,
    body: CallHeader,
    auth: Result<Option<auth_unix>, auth_stat>,
    data: Vec<u8>,
    arguments_start: usize,
}

impl TryFrom<CompleteRpcMessage> for IncomingRpcMessage {
    type Error = anyhow::Error;

    fn try_from(packed: CompleteRpcMessage) -> Result<Self, Self::Error> {
        let data = packed.0;
        let mut input = data.as_slice();
        let xid = u32::unpack(&mut input)?.0;
        ensure!(
            u32::unpack(&mut input)?.0 == 0,
            "Expected RPC CALL for XID {xid}"
        );
        let rpcvers = u32::unpack(&mut input)?.0;
        let mut body = CallHeader {
            rpcvers,
            prog: 0,
            vers: 0,
            proc: 0,
        };
        let auth = if rpcvers == RPC_VERSION_2 {
            body.prog = u32::unpack(&mut input)?.0;
            body.vers = u32::unpack(&mut input)?.0;
            body.proc = u32::unpack(&mut input)?.0;
            decode_auth(&mut input)
        } else {
            Ok(None)
        };
        let arguments_start = data.len() - input.len();

        Ok(Self {
            xid,
            body,
            auth,
            data,
            arguments_start,
        })
    }
}

// nfs3_types 0.5.3 allocates opaque values before checking the bytes exist.
pub fn take_opaque<'a>(input: &mut &'a [u8], max_len: usize) -> anyhow::Result<&'a [u8]> {
    let len = u32::unpack(input)?.0 as usize;
    ensure!(len <= max_len, "XDR opaque length exceeds limit");
    let Some((body, tail)) = input.split_at_checked(len) else {
        bail!("Truncated XDR opaque data");
    };
    *input = tail
        .get(len.wrapping_neg() & 3..)
        .ok_or_else(|| anyhow::anyhow!("Truncated XDR padding"))?;
    Ok(body)
}

fn decode_auth(input: &mut &[u8]) -> Result<Option<auth_unix>, auth_stat> {
    let credential = u32::unpack(input).map_err(|_| auth_stat::AUTH_BADCRED)?.0;
    let credential_body = take_opaque(input, MAX_AUTH_BODY).map_err(|_| auth_stat::AUTH_BADCRED)?;
    let verifier = u32::unpack(input).map_err(|_| auth_stat::AUTH_BADVERF)?.0;
    take_opaque(input, MAX_AUTH_BODY).map_err(|_| auth_stat::AUTH_BADVERF)?;

    if verifier != auth_flavor::AUTH_NULL as u32 {
        return Err(auth_stat::AUTH_TOOWEAK);
    }
    match credential {
        flavor if flavor == auth_flavor::AUTH_NULL as u32 => Ok(None),
        flavor if flavor == auth_flavor::AUTH_UNIX as u32 => decode_auth_sys(credential_body)
            .map(Some)
            .map_err(|_| auth_stat::AUTH_BADCRED),
        _ => Err(auth_stat::AUTH_TOOWEAK),
    }
}

fn decode_auth_sys(mut input: &[u8]) -> anyhow::Result<auth_unix> {
    let stamp = u32::unpack(&mut input)?.0;
    let machinename = take_opaque(&mut input, MAX_MACHINE_NAME)?;
    let uid = u32::unpack(&mut input)?.0;
    let gid = u32::unpack(&mut input)?.0;
    let count = u32::unpack(&mut input)?.0 as usize;
    ensure!(
        count <= MAX_GIDS && input.len() == count * 4,
        "Invalid AUTH_SYS group array"
    );
    let gids = (0..count)
        .map(|_| u32::unpack(&mut input).map(|(gid, _)| gid))
        .collect::<Result<_, _>>()?;
    Ok(auth_unix {
        stamp,
        machinename: Opaque::owned(machinename.to_vec()),
        uid,
        gid,
        gids,
    })
}

impl IncomingRpcMessage {
    pub const fn xid(&self) -> u32 {
        self.xid
    }
    pub const fn body(&self) -> &CallHeader {
        &self.body
    }

    pub const fn take_auth(&mut self) -> Result<Option<auth_unix>, auth_stat> {
        std::mem::replace(&mut self.auth, Ok(None))
    }

    pub fn arguments(&self) -> &[u8] {
        &self.data[self.arguments_start..]
    }

    pub fn into_success_reply<T>(self, message: &T) -> anyhow::Result<HandleResult>
    where
        T: Pack + 'static,
    {
        let rpc = rpc_msg {
            xid: self.xid,
            body: msg_body::REPLY(reply_body::MSG_ACCEPTED(accepted_reply {
                verf: opaque_auth::default(),
                reply_data: accept_stat_data::SUCCESS,
            })),
        };

        pack(&rpc, message).map(HandleResult::Reply)
    }

    pub fn into_rpc_mismatch(self) -> anyhow::Result<HandleResult> {
        let reply =
            reply_body::MSG_DENIED(rejected_reply::rpc_mismatch(RPC_VERSION_2, RPC_VERSION_2));

        let rpc = rpc_msg {
            xid: self.xid,
            body: msg_body::REPLY(reply),
        };
        pack(&rpc, &Void).map(HandleResult::Reply)
    }

    pub fn into_auth_error(self, stat: auth_stat) -> anyhow::Result<HandleResult> {
        let rpc = rpc_msg {
            xid: self.xid,
            body: msg_body::REPLY(reply_body::MSG_DENIED(rejected_reply::auth_error(stat))),
        };
        pack(&rpc, &Void).map(HandleResult::Reply)
    }

    pub fn into_error_reply(self, err: accept_stat_data) -> anyhow::Result<HandleResult> {
        let rpc = rpc_msg {
            xid: self.xid,
            body: msg_body::REPLY(reply_body::MSG_ACCEPTED(accepted_reply {
                verf: opaque_auth::default(),
                reply_data: err,
            })),
        };
        pack(&rpc, &Void).map(HandleResult::Reply)
    }
}

pub enum HandleResult {
    Reply(CompleteRpcMessage),
    NoReply,
}

fn pack<T>(rpc: &rpc_msg, message: &T) -> anyhow::Result<CompleteRpcMessage>
where
    T: Pack + 'static,
{
    let Some(size) = rpc
        .packed_size()
        .checked_add(message.packed_size())
        .filter(|&size| size <= MAX_REPLY_SIZE as usize)
    else {
        bail!("RPC reply exceeds size limit");
    };

    let mut data = vec![0; size];
    let mut output = data.as_mut_slice();
    rpc.pack(&mut output)?;
    message.pack(&mut output)?;
    ensure!(
        output.is_empty(),
        "RPC reply did not fill its declared size"
    );
    Ok(CompleteRpcMessage(data))
}

#[cfg(test)]
mod tests {
    use super::{ErrorKind, MAX_REQUEST_SIZE, read_fragment};

    #[tokio::test]
    async fn oversized_fragment_does_not_grow_the_record_buffer() {
        let mut data = vec![0; 4];
        let capacity = data.capacity();
        let mut input = tokio::io::empty();
        let result = read_fragment(&mut input, &mut data, MAX_REQUEST_SIZE).await;
        assert!(matches!(result, Err(error) if error.kind() == ErrorKind::InvalidData));
        assert_eq!(data.len(), 4);
        assert_eq!(data.capacity(), capacity);
    }
}
