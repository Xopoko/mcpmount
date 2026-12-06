// Modified in mcpmount, from nfs3_server.
use std::sync::Arc;
use std::time::Duration;

use nfs3_types::rpc::auth_unix;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::context::RPCContext;
use crate::transaction_tracker::TransactionTracker;
use crate::vfs::adapters::ReadOnlyAdapter;
use crate::vfs::handle::FileHandleConverter;
use crate::vfs::{NfsFileSystem, NfsReadFileSystem};

/// Serve accepted connected streams using one filesystem and file handle generation.
pub struct NfsStreamServer<T: NfsFileSystem> {
    fs: Arc<T>,
    file_handle_converter: FileHandleConverter,
}

impl<T: NfsReadFileSystem + 'static> NfsStreamServer<ReadOnlyAdapter<T>> {
    pub fn read_only(fs: T) -> Self {
        Self::new(ReadOnlyAdapter::new(fs))
    }
}

impl<T: NfsFileSystem + 'static> NfsStreamServer<T> {
    pub fn new(fs: T) -> Self {
        Self {
            fs: Arc::new(fs),
            file_handle_converter: FileHandleConverter::new(),
        }
    }

    pub async fn serve(
        &self,
        stream: impl AsyncRead + AsyncWrite + Unpin + 'static,
    ) -> anyhow::Result<()> {
        let context = RPCContext {
            local_port: 0,
            client_addr: "local stream".to_owned(),
            auth: auth_unix::default(),
            vfs: self.fs.clone(),
            mount_signal: None,
            export_name: Arc::new("/".to_owned()),
            transaction_tracker: Arc::new(TransactionTracker::new(
                Duration::from_secs(60),
                256,
                2048,
            )),
            file_handle_converter: self.file_handle_converter,
        };
        crate::tcp::process_socket(stream, context).await
    }
}
