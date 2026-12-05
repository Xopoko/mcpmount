// Modified in mcpmount, a project based on openai/mcpfs.
#[cfg(any(windows, test))]
pub(crate) mod windows;

use std::io;
use std::process::Stdio;
use std::time::Duration;

use rmcp::model::{ClientJsonRpcMessage, ServerJsonRpcMessage};
use rmcp::service::{RoleClient, ServiceRole};
use rmcp::transport::{Transport, async_rw::AsyncRwTransport};
use serde_json::Value;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::catalog_result::CatalogRequests;

/// Use the SDK's bounded newline transport with a raw result type so request
/// correlation can select the decoder before the SDK interprets the response.
#[derive(Clone, Copy, Debug)]
struct RawClient;

impl ServiceRole for RawClient {
    type Req = <RoleClient as ServiceRole>::Req;
    type Resp = <RoleClient as ServiceRole>::Resp;
    type Not = <RoleClient as ServiceRole>::Not;
    type PeerReq = <RoleClient as ServiceRole>::PeerReq;
    type PeerResp = Value;
    type PeerNot = <RoleClient as ServiceRole>::PeerNot;
    type InitializeError = <RoleClient as ServiceRole>::InitializeError;
    type Info = <RoleClient as ServiceRole>::Info;
    type PeerInfo = <RoleClient as ServiceRole>::PeerInfo;
    const IS_CLIENT: bool = true;
}

pub(crate) struct StdioTransport {
    child: Child,
    transport: AsyncRwTransport<RawClient, ChildStdout, ChildStdin>,
    catalog: CatalogRequests,
}

impl StdioTransport {
    pub(crate) fn spawn(mut command: Command) -> io::Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().expect("piped child stdout");
        let stdin = child.stdin.take().expect("piped child stdin");
        Ok(Self {
            child,
            transport: AsyncRwTransport::new(stdout, stdin),
            catalog: CatalogRequests::default(),
        })
    }
}

impl Transport<RoleClient> for StdioTransport {
    type Error = io::Error;

    fn send(
        &mut self,
        message: ClientJsonRpcMessage,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        self.catalog.sent(&message);
        self.transport.send(message)
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        while let Some(message) = self.transport.receive().await {
            match self.catalog.decode(message) {
                Ok(message) => return Some(message),
                Err(error) => {
                    eprintln!("mcpfs: decoding stdio response: {error}");
                }
            }
        }
        None
    }

    async fn close(&mut self) -> io::Result<()> {
        self.transport.close().await?;
        match tokio::time::timeout(Duration::from_secs(3), self.child.wait()).await {
            Ok(status) => status.map(|_| ()),
            Err(_) => self.child.kill().await,
        }
    }
}
