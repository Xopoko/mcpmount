// Modified in mcpmount, a project based on openai/mcpfs.
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(windows, test))]
pub(crate) mod windows;
#[cfg(any(windows, target_os = "macos", test))]
mod write_order;

use std::io;
use std::process::Stdio;
use std::time::Duration;

use rmcp::model::{ClientJsonRpcMessage, ServerJsonRpcMessage};
#[cfg(any(windows, target_os = "macos"))]
use rmcp::model::{ClientNotification, GetExtensions};
use rmcp::service::{RoleClient, ServiceRole};
use rmcp::transport::{Transport, async_rw::AsyncRwTransport};
use serde_json::Value;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::catalog_result::CatalogRequests;

#[cfg(any(windows, target_os = "macos"))]
pub(crate) use write_order::{RequestWrite, SkippedWrite};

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
    #[cfg(windows)]
    job: windows::job::Job,
    #[cfg(target_os = "macos")]
    group: macos::ProcessGroup,
    #[cfg(any(windows, target_os = "macos"))]
    write_order: write_order::WriteOrder,
}

impl StdioTransport {
    pub(crate) fn spawn(mut command: Command) -> io::Result<Self> {
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        #[cfg(windows)]
        let (mut child, job) = windows::job::Job::spawn(&mut command)?;
        #[cfg(target_os = "macos")]
        command.process_group(0).kill_on_drop(true);
        #[cfg(not(windows))]
        let mut child = command.spawn()?;
        #[cfg(target_os = "macos")]
        let group = macos::ProcessGroup::new(child.id().expect("new child has a PID"));
        let stdout = child.stdout.take().expect("piped child stdout");
        let stdin = child.stdin.take().expect("piped child stdin");
        Ok(Self {
            child,
            transport: AsyncRwTransport::new(stdout, stdin),
            catalog: CatalogRequests::default(),
            #[cfg(windows)]
            job,
            #[cfg(target_os = "macos")]
            group,
            #[cfg(any(windows, target_os = "macos"))]
            write_order: write_order::WriteOrder::new(),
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
        #[cfg(any(windows, target_os = "macos"))]
        {
            if matches!(&message, ClientJsonRpcMessage::Notification(not)
                if matches!(&not.notification, ClientNotification::CancelledNotification(cancel)
                    if cancel.extensions.get::<SkippedWrite>().is_some()))
            {
                return futures::future::Either::Left(std::future::ready(Ok(())));
            }
            let request = match &message {
                ClientJsonRpcMessage::Request(request) => {
                    request.request.extensions().get::<RequestWrite>().cloned()
                }
                _ => None,
            };
            futures::future::Either::Right(
                self.write_order
                    .queue(request, self.transport.send(message)),
            )
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        self.transport.send(message)
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        while let Some(message) = self.transport.receive().await {
            match self.catalog.decode(message) {
                Ok(message) => return Some(message),
                Err(error) => {
                    crate::report(format_args!("decoding stdio response: {error}"));
                }
            }
        }
        None
    }

    #[cfg(not(target_os = "macos"))]
    async fn close(&mut self) -> io::Result<()> {
        #[cfg(windows)]
        self.write_order.close();
        let graceful = async {
            self.transport.close().await?;
            self.child.wait().await
        };
        match tokio::time::timeout(Duration::from_secs(3), graceful).await {
            Ok(status) => status.map(|_| ()),
            Err(_) => {
                #[cfg(windows)]
                {
                    self.job.terminate()?;
                    self.child.wait().await.map(|_| ())
                }
                #[cfg(not(windows))]
                self.child.kill().await
            }
        }
    }

    #[cfg(target_os = "macos")]
    async fn close(&mut self) -> io::Result<()> {
        self.write_order.close();
        let graceful = async {
            self.transport.close().await?;
            self.group.wait_for_exit().await
        };
        let outcome = tokio::time::timeout(Duration::from_secs(3), graceful).await;
        self.group.terminate();
        let kill = if matches!(outcome, Ok(Ok(()))) {
            Ok(())
        } else {
            self.child.start_kill()
        };
        let status = tokio::time::timeout(Duration::from_secs(1), self.child.wait())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "reaping stdio server timed out"))?
            .map(|_| ());
        match outcome {
            Ok(result) => result.and(kill).and(status),
            Err(_) => kill.and(status),
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.group.terminate();
    }
}
