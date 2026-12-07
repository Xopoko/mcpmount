// Modified in mcpmount, a project based on openai/mcpfs.
mod cache;
mod catalog_budget;
mod catalog_result;
mod credential;
mod helper_process;
mod http;
mod mcp;
mod policy;
mod search;
mod session;
mod stdio;
mod tool;
mod tool_filter;
mod tree;

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{self, Write};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::{Map, Value};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::cache::{Cache, FetchTime};
use crate::tree::{Kind, MIME, Node, Tree};

pub use search::{run as search_script, run_index as search_index};
pub use session::{Server, Sessions, parse_mount};
pub use tool::{Descriptor, SearchRow, input as tool_input};

pub const ROOT: u64 = tree::ROOT;
pub const MAX_TOOL_INPUT: usize = 8 * 1024 * 1024;
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_OBSERVED_MIME_BYTES: usize = 1024 * 1024;

#[cfg(any(windows, target_os = "macos"))]
type DiagnosticSink = fn(std::fmt::Arguments<'_>);

#[cfg(any(windows, target_os = "macos"))]
static DIAGNOSTIC_SINK: std::sync::OnceLock<DiagnosticSink> = std::sync::OnceLock::new();

/// Route diagnostics through the mounting adapter.
#[cfg(any(windows, target_os = "macos"))]
pub fn set_diagnostic_sink(sink: DiagnosticSink) {
    let _ = DIAGNOSTIC_SINK.set(sink);
}

fn report(args: std::fmt::Arguments<'_>) {
    #[cfg(any(windows, target_os = "macos"))]
    if let Some(sink) = DIAGNOSTIC_SINK.get() {
        sink(format_args!("mcpfs: {args}"));
        return;
    }
    let _ = writeln!(io::stderr().lock(), "mcpfs: {args}");
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FsError {
    NotFound,
    NotDirectory,
    IsDirectory,
    BadHandle,
    NoAttribute,
    NotTool,
    TooManyOpenFiles,
    SnapshotBudget,
    Io,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileKind {
    Directory,
    File,
}

impl FileKind {
    fn of(node: &Node) -> Self {
        match node.entry.kind {
            Kind::Directory => Self::Directory,
            _ => Self::File,
        }
    }
}

/// The role of a catalog inode, including skill resources and executable files.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InodeKind {
    Directory,
    Tool,
    Search,
    Resource,
    SkillFile,
}

/// Name projection and lookup rules for the mounted namespace.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NamingPolicy {
    #[default]
    Posix,
    Windows,
}

/// Bytes exposed by tool and search inodes.
#[derive(Clone)]
pub enum ToolForm {
    Bash {
        helper: PathBuf,
        interpreter: PathBuf,
    },
    Executable(Arc<[u8]>),
}

pub(crate) const DEFAULT_BASH: &str = "/bin/bash";

impl ToolForm {
    /// Generate scripts for clients that have Bash at /bin/bash.
    pub fn bash(helper: impl Into<PathBuf>) -> Self {
        Self::Bash {
            helper: helper.into(),
            interpreter: DEFAULT_BASH.into(),
        }
    }
}

/// Catalog projection and the default deadline for resource reads and tool calls.
pub struct MountOptions {
    pub request_timeout: Duration,
    pub naming: NamingPolicy,
    pub tools: ToolForm,
}

impl MountOptions {
    /// Linux scripts invoke the helper at this path, as seen by the client.
    pub fn posix(helper: impl Into<PathBuf>) -> Self {
        Self {
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            naming: NamingPolicy::Posix,
            tools: ToolForm::bash(helper),
        }
    }

    /// Every tool and search inode serves the same executable image.
    pub fn windows(image: Arc<[u8]>) -> Self {
        Self {
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            naming: NamingPolicy::Windows,
            tools: ToolForm::Executable(image),
        }
    }
}

pub struct Attr {
    pub ino: u64,
    pub size: u64,
    pub perm: u16,
    pub kind: FileKind,
    pub nlink: u32,
    pub timestamp: SystemTime,
    pub modified: SystemTime,
}

pub struct DirEntry<'a> {
    pub name: &'a str,
    pub ino: u64,
    pub kind: FileKind,
    pub next_offset: usize,
}

pub struct Opened {
    pub fh: u64,
    pub immutable: bool,
}

pub struct ReadBytes {
    file: Arc<OpenFile>,
    range: Range<usize>,
}

impl AsRef<[u8]> for ReadBytes {
    fn as_ref(&self) -> &[u8] {
        &self.file.bytes[self.range.clone()]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolStatus {
    Json,
    Error,
    Text,
}

pub struct ToolOutput {
    /// Compact JSON, including the encoded string for verbatim text.
    pub bytes: Vec<u8>,
    pub status: ToolStatus,
}

struct OpenFile {
    ino: u64,
    bytes: Arc<[u8]>,
    modified: SystemTime,
    _handle: Option<OwnedSemaphorePermit>,
    _snapshot: Option<OwnedSemaphorePermit>,
}

/// Optional limits for adapters serving untrusted filesystem clients.
pub struct OpenLimits {
    pub handles: usize,
    pub snapshot_bytes: usize,
}

struct OpenBudget {
    handles: Arc<Semaphore>,
    snapshots: Arc<Semaphore>,
}

struct ObservedResource {
    size: u64,
    mime: Option<String>,
    digest: [u8; 32],
    fetched: FetchTime,
    modified: SystemTime,
}

#[derive(Default)]
struct Handles {
    open: HashMap<u64, Arc<OpenFile>>,
    // Attributes remain available after the cached bytes are evicted.
    observed: HashMap<u64, ObservedResource>,
    observed_mime_bytes: usize,
}

impl Handles {
    fn observe(
        &mut self,
        ino: u64,
        mut resource: ObservedResource,
        limit_mime: bool,
    ) -> SystemTime {
        let previous = self.observed.get(&ino);
        if let Some(previous) = previous {
            let unchanged = previous.digest == resource.digest;
            // An in-flight fetch can finish after a newer one if invalidation
            // detached its cache slot. Give it a snapshot without rolling back stat.
            if previous.fetched.started > resource.fetched.started {
                return if unchanged {
                    previous.modified
                } else {
                    resource.fetched.timestamp
                };
            }
            resource.modified = if unchanged {
                if resource.mime.is_none() {
                    resource.mime = previous.mime.clone();
                }
                previous.modified
            } else {
                resource
                    .fetched
                    .timestamp
                    .max(previous.modified + Duration::from_nanos(1))
            };
        }
        self.observed_mime_bytes -= previous
            .and_then(|entry| entry.mime.as_ref())
            .map_or(0, String::capacity);
        if limit_mime
            && self.observed_mime_bytes + resource.mime.as_ref().map_or(0, String::capacity)
                > MAX_OBSERVED_MIME_BYTES
        {
            resource.mime = None;
        }
        self.observed_mime_bytes += resource.mime.as_ref().map_or(0, String::capacity);
        let modified = resource.modified;
        self.observed.insert(ino, resource);
        modified
    }
}

struct Backend {
    client: mcp::Client,
    cache: Cache,
    request_timeout: Duration,
}

struct InvalidateAfterTool<'a>(&'a Cache);

impl Drop for InvalidateAfterTool<'_> {
    fn drop(&mut self) {
        self.0.clear();
    }
}

/// A frozen MCP namespace with live clients, cached resource reads and open handles.
pub struct Vfs {
    tree: Tree,
    backends: Vec<Backend>,
    handles: Mutex<Handles>,
    open_budget: Option<OpenBudget>,
    policy: Option<policy::CommandPolicy>,
    next: AtomicU64,
    mounted: SystemTime,
}

impl Vfs {
    /// Discover the namespace and apply the mount options and any open-file limits.
    pub async fn connect(
        servers: Vec<Server>,
        options: MountOptions,
        limits: Option<OpenLimits>,
    ) -> anyhow::Result<(Arc<Self>, Sessions)> {
        Self::connect_inner(servers, options, limits, std::future::pending())
            .await
            .map(|mounted| mounted.expect("startup has no external stop signal"))
    }

    /// Cancel Windows discovery and shut down any sessions that have connected.
    #[cfg(any(windows, target_os = "macos"))]
    pub async fn connect_cancellable(
        servers: Vec<Server>,
        options: MountOptions,
        limits: Option<OpenLimits>,
        stop: impl Future<Output = ()>,
    ) -> anyhow::Result<Option<(Arc<Self>, Sessions)>> {
        Self::connect_inner(servers, options, limits, stop).await
    }

    async fn connect_inner(
        servers: Vec<Server>,
        options: MountOptions,
        limits: Option<OpenLimits>,
        stop: impl Future<Output = ()>,
    ) -> anyhow::Result<Option<(Arc<Self>, Sessions)>> {
        let open_budget = if let Some(limits) = limits {
            anyhow::ensure!(
                limits.handles <= Semaphore::MAX_PERMITS
                    && limits.snapshot_bytes <= Semaphore::MAX_PERMITS,
                "open limits exceed semaphore capacity"
            );
            Some(OpenBudget {
                handles: Arc::new(Semaphore::new(limits.handles)),
                snapshots: Arc::new(Semaphore::new(limits.snapshot_bytes)),
            })
        } else {
            None
        };
        anyhow::ensure!(
            !options.request_timeout.is_zero(),
            "request timeout must be positive"
        );
        // Sessions keep the order of the servers they were started from.
        let timeouts: Vec<_> = servers
            .iter()
            .map(|server| server.request_timeout(options.request_timeout))
            .collect();
        let policy = session::command_policy(&servers);
        let Some((tree, sessions)) =
            session::start_servers(servers, options.naming, options.tools, stop).await?
        else {
            return Ok(None);
        };
        let backends = sessions
            .0
            .iter()
            .zip(timeouts)
            .map(|(service, request_timeout)| Backend {
                client: service.peer().clone(),
                cache: service.service().clone(),
                request_timeout,
            })
            .collect();
        let vfs = Self {
            tree,
            backends,
            handles: Mutex::default(),
            open_budget,
            policy,
            next: AtomicU64::new(1),
            mounted: SystemTime::now(),
        };
        Ok(Some((Arc::new(vfs), sessions)))
    }

    fn node(&self, ino: u64) -> Result<&Node, FsError> {
        self.tree.node(ino).ok_or(FsError::NotFound)
    }

    /// Return the server's request timeout for content fetched over MCP.
    #[cfg(target_os = "macos")]
    pub fn fetch_request_timeout(&self, ino: u64) -> Result<Option<Duration>, FsError> {
        let node = self.node(ino)?;
        Ok(matches!(node.entry.kind, Kind::Resource(_))
            .then(|| self.backends[node.server].request_timeout))
    }

    pub fn lookup(&self, parent: u64, name: &OsStr) -> Result<Attr, FsError> {
        let dir = self.node(parent)?;
        if FileKind::of(dir) != FileKind::Directory {
            return Err(FsError::NotDirectory);
        }
        let ino = match name.to_str() {
            Some(".") => parent,
            Some("..") => dir.parent,
            Some(name) => self.tree.child(dir, name).ok_or(FsError::NotFound)?,
            None => return Err(FsError::NotFound),
        };
        self.attr(ino, None)
    }

    /// Resolve a component and return the spelling published by the Windows mount.
    #[cfg(windows)]
    pub fn lookup_windows(&self, parent: u64, name: &str) -> Result<(&str, u64), FsError> {
        let dir = self.node(parent)?;
        if FileKind::of(dir) != FileKind::Directory {
            return Err(FsError::NotDirectory);
        }
        Tree::windows_child(dir, name).ok_or(FsError::NotFound)
    }

    pub fn attr(&self, ino: u64, fh: Option<u64>) -> Result<Attr, FsError> {
        let node = self.node(ino)?;
        let (perm, size, modified) = match &node.entry.kind {
            Kind::Directory => (0o500, 0, self.mounted),
            Kind::Tool(tool) => (0o500, tool.executable.image.len() as u64, self.mounted),
            Kind::Search(executable) => (0o500, executable.image.len() as u64, self.mounted),
            Kind::Resource(_) => {
                let handles = self.handles.lock().unwrap();
                let (size, modified) = fh
                    .and_then(|id| handles.open.get(&id))
                    .filter(|file| file.ino == ino)
                    .map(|file| (file.bytes.len() as u64, file.modified))
                    .or_else(|| {
                        handles
                            .observed
                            .get(&ino)
                            .map(|entry| (entry.size, entry.modified))
                    })
                    .unwrap_or((node.entry.size, self.mounted));
                (0o400, size, modified)
            }
        };
        Ok(Attr {
            ino,
            size,
            perm,
            kind: FileKind::of(node),
            nlink: node.nlink,
            timestamp: self.mounted,
            modified,
        })
    }

    pub fn readdir(
        &self,
        ino: u64,
        offset: usize,
    ) -> Result<impl Iterator<Item = DirEntry<'_>>, FsError> {
        let dir = self.node(ino)?;
        if FileKind::of(dir) != FileKind::Directory {
            return Err(FsError::NotDirectory);
        }
        Ok([(".", ino), ("..", dir.parent)]
            .into_iter()
            .skip(offset)
            .chain(
                dir.children
                    .iter()
                    .skip(offset.saturating_sub(2))
                    .map(|(name, child)| (name.as_str(), *child)),
            )
            .enumerate()
            .map(move |(index, (name, ino))| DirEntry {
                name,
                ino,
                kind: FileKind::of(self.tree.node(ino).unwrap()),
                next_offset: offset + index + 1,
            }))
    }

    pub async fn open(&self, ino: u64) -> Result<Opened, FsError> {
        let node = self.node(ino)?;
        if matches!(node.entry.kind, Kind::Directory) {
            return Err(FsError::IsDirectory);
        }
        let handle = self
            .open_budget
            .as_ref()
            .map(|budget| {
                budget
                    .handles
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| FsError::TooManyOpenFiles)
            })
            .transpose()?;
        let (bytes, metadata) = match &node.entry.kind {
            Kind::Directory => unreachable!(),
            Kind::Tool(tool) => (tool.executable.image.clone(), None),
            Kind::Search(executable) => (executable.image.clone(), None),
            Kind::Resource(resource) => {
                let backend = &self.backends[node.server];
                let data = backend
                    .cache
                    .read(&backend.client, resource, backend.request_timeout)
                    .await
                    .map_err(|e| {
                        report(format_args!("resources/read: {e:#}"));
                        FsError::Io
                    })?;
                (data.bytes, Some((data.mime, data.digest, data.fetched)))
            }
        };
        // The catalog already owns script bytes. Charge each resource snapshot,
        // including shared cache hits, so cache eviction cannot increase this budget.
        let snapshot = self
            .open_budget
            .as_ref()
            .filter(|_| metadata.is_some() && !bytes.is_empty())
            .map(|budget| {
                let size = u32::try_from(bytes.len()).map_err(|_| FsError::SnapshotBudget)?;
                budget
                    .snapshots
                    .clone()
                    .try_acquire_many_owned(size)
                    .map_err(|_| FsError::SnapshotBudget)
            })
            .transpose()?;
        let fh = self.next.fetch_add(1, Ordering::Relaxed);
        let immutable = metadata.is_none();
        let mut handles = self.handles.lock().unwrap();
        let modified = if let Some((mime, digest, fetched)) = metadata {
            handles.observe(
                ino,
                ObservedResource {
                    size: bytes.len() as u64,
                    mime,
                    digest,
                    fetched,
                    modified: self.mounted,
                },
                self.open_budget.is_some(),
            )
        } else {
            self.mounted
        };
        handles.open.insert(
            fh,
            Arc::new(OpenFile {
                ino,
                bytes,
                modified,
                _handle: handle,
                _snapshot: snapshot,
            }),
        );
        Ok(Opened { fh, immutable })
    }

    pub fn read(&self, ino: u64, fh: u64, offset: u64, size: u32) -> Result<ReadBytes, FsError> {
        let file = self
            .handles
            .lock()
            .unwrap()
            .open
            .get(&fh)
            .filter(|file| file.ino == ino)
            .cloned()
            .ok_or(FsError::BadHandle)?;
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(file.bytes.len());
        let end = start.saturating_add(size as usize).min(file.bytes.len());
        Ok(ReadBytes {
            file,
            range: start..end,
        })
    }

    pub fn release(&self, ino: u64, fh: u64) -> bool {
        let file = {
            let mut handles = self.handles.lock().unwrap();
            if handles.open.get(&fh).map(|file| file.ino) != Some(ino) {
                return false;
            }
            handles.open.remove(&fh)
        };
        file.is_some()
    }

    pub fn clear_handles(&self) {
        let open = std::mem::take(&mut self.handles.lock().unwrap().open);
        drop(open);
    }

    pub fn getxattr(&self, ino: u64, name: &OsStr) -> Result<Cow<'_, [u8]>, FsError> {
        let node = self.node(ino)?;
        if name == MIME
            && let Some(mime) = self
                .handles
                .lock()
                .unwrap()
                .observed
                .get(&ino)
                .and_then(|entry| entry.mime.clone())
        {
            return Ok(Cow::Owned(mime.into_bytes()));
        }
        name.to_str()
            .and_then(|name| node.entry.attrs.get(name))
            .map(|bytes| Cow::Borrowed(bytes.as_slice()))
            .ok_or(FsError::NoAttribute)
    }

    pub fn listxattr(&self, ino: u64) -> Result<Vec<&'static str>, FsError> {
        let node = self.node(ino)?;
        let mut names: Vec<_> = node.entry.attrs.keys().copied().collect();
        if !node.entry.attrs.contains_key(MIME)
            && self
                .handles
                .lock()
                .unwrap()
                .observed
                .get(&ino)
                .is_some_and(|entry| entry.mime.is_some())
        {
            names.push(MIME);
        }
        Ok(names)
    }

    /// Identify an inode without opening it or sending an MCP request.
    pub fn inode_kind(&self, ino: u64) -> Result<InodeKind, FsError> {
        let entry = &self.node(ino)?.entry;
        Ok(match entry.kind {
            Kind::Directory => InodeKind::Directory,
            Kind::Tool(_) => InodeKind::Tool,
            Kind::Search(_) => InodeKind::Search,
            Kind::Resource(_) if self.tree.is_windows_skill_file(ino) => InodeKind::SkillFile,
            Kind::Resource(_) => InodeKind::Resource,
        })
    }

    /// Return the immutable descriptor of an open executable tool or search file.
    pub fn open_descriptor(&self, ino: u64, fh: u64) -> Result<Arc<[u8]>, FsError> {
        let executable = match &self.node(ino)?.entry.kind {
            Kind::Tool(tool) => &tool.executable,
            Kind::Search(executable) => executable,
            _ => return Err(FsError::NotTool),
        };
        let open = self.handles.lock().unwrap();
        if open.open.get(&fh).map(|file| file.ino) != Some(ino) {
            return Err(FsError::BadHandle);
        }
        executable.descriptor.clone().ok_or(FsError::NotTool)
    }

    pub fn validate_tool(&self, ino: u64, fh: u64) -> Result<(), FsError> {
        if !matches!(
            self.tree.node(ino).map(|node| &node.entry.kind),
            Some(Kind::Tool(_))
        ) {
            return Err(FsError::NotTool);
        }
        let handles = self.handles.lock().unwrap();
        if handles.open.get(&fh).map(|file| file.ino) != Some(ino) {
            return Err(FsError::BadHandle);
        }
        Ok(())
    }

    pub async fn invoke(
        &self,
        ino: u64,
        fh: u64,
        arguments: Map<String, Value>,
    ) -> Result<ToolOutput, FsError> {
        self.invoke_output(ino, fh, arguments, None).await
    }

    /// Invoke an open tool and send MCP cancellation when the adapter closes its handle.
    pub async fn invoke_cancellable(
        &self,
        ino: u64,
        fh: u64,
        arguments: Map<String, Value>,
        cancelled: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<ToolOutput, FsError> {
        self.invoke_output(ino, fh, arguments, Some(cancelled))
            .await
    }

    /// Serialize the result into the supplied writer. The argument reservation
    /// follows the transport's request until the transport drops it.
    pub async fn invoke_cancellable_into<W: Write + Send + 'static>(
        &self,
        ino: u64,
        fh: u64,
        arguments: Map<String, Value>,
        cancelled: tokio::sync::oneshot::Receiver<()>,
        reservation: Option<OwnedSemaphorePermit>,
        writer: W,
    ) -> Result<(W, Result<ToolStatus, serde_json::Error>), FsError> {
        self.invoke_inner(ino, fh, arguments, Some(cancelled), reservation, writer)
            .await?
            .map_err(|_| FsError::Io)
    }

    async fn invoke_output(
        &self,
        ino: u64,
        fh: u64,
        arguments: Map<String, Value>,
        cancelled: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Result<ToolOutput, FsError> {
        // Keep serde_json::to_vec's initial capacity for callers that budget it.
        const INITIAL_OUTPUT_CAPACITY: usize = 128;
        let error = match self
            .invoke_inner(
                ino,
                fh,
                arguments,
                cancelled,
                None,
                Vec::with_capacity(INITIAL_OUTPUT_CAPACITY),
            )
            .await?
        {
            Ok((bytes, Ok(status))) => return Ok(ToolOutput { bytes, status }),
            Ok((_, Err(error))) => anyhow::Error::from(error),
            Err(error) => anyhow::Error::from(error),
        };
        let mut bytes = Vec::with_capacity(INITIAL_OUTPUT_CAPACITY);
        mcp::write_call_error(&mut bytes, error).unwrap();
        Ok(ToolOutput {
            bytes,
            status: ToolStatus::Error,
        })
    }

    async fn invoke_inner<W: Write + Send + 'static>(
        &self,
        ino: u64,
        fh: u64,
        arguments: Map<String, Value>,
        mut cancelled: Option<tokio::sync::oneshot::Receiver<()>>,
        reservation: Option<OwnedSemaphorePermit>,
        mut writer: W,
    ) -> Result<Result<mcp::WrittenToolOutput<W>, tokio::task::JoinError>, FsError> {
        self.validate_tool(ino, fh)?;
        let node = self.node(ino)?;
        let Kind::Tool(tool) = &node.entry.kind else {
            return Err(FsError::NotTool);
        };
        let backend = &self.backends[node.server];
        if let Some(policy) = &self.policy {
            let closed = async {
                if let Some(cancelled) = &mut cancelled {
                    let _ = cancelled.await;
                } else {
                    std::future::pending().await
                }
            };
            let error = tokio::select! {
                biased;
                _ = closed => Some("tool handle closed".to_owned()),
                result = policy.check(node.server, &tool.name, &arguments) => {
                    result.err().map(|reason| format!("denied by policy: {reason}"))
                }
            };
            if let Some(error) = error {
                let status = mcp::write_call_error(&mut writer, error).map(|()| ToolStatus::Error);
                return Ok(Ok((writer, status)));
            }
        }
        // A failed or cancelled invocation may still have changed remote state.
        let _invalidate = InvalidateAfterTool(&backend.cache);
        Ok(mcp::call(
            &backend.client,
            &tool.name,
            arguments,
            backend.request_timeout,
            cancelled,
            reservation,
            writer,
        )
        .await)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Instant, UNIX_EPOCH};

    use super::*;

    #[test]
    fn unchanged_resource_keeps_last_supplied_mime() {
        let started = Instant::now();
        let resource = |ordinal: u64, byte, mime: Option<&str>| {
            let age = Duration::from_secs(ordinal);
            ObservedResource {
                size: 1,
                mime: mime.map(str::to_owned),
                digest: [byte; 32],
                fetched: FetchTime {
                    started: started + age,
                    timestamp: UNIX_EPOCH + age,
                },
                modified: UNIX_EPOCH,
            }
        };
        let mut handles = Handles::default();
        let ino = ROOT + 1;

        handles.observe(ino, resource(0, 1, Some("text/plain")), true);
        let retained_mime_bytes = handles.observed_mime_bytes;
        handles.observe(ino, resource(1, 1, None), true);
        assert_eq!(handles.observed[&ino].mime.as_deref(), Some("text/plain"));
        assert_eq!(handles.observed_mime_bytes, retained_mime_bytes);

        handles.observe(ino, resource(2, 1, Some("text/markdown")), true);
        assert_eq!(
            handles.observed[&ino].mime.as_deref(),
            Some("text/markdown")
        );

        handles.observe(ino, resource(3, 2, None), true);
        assert!(handles.observed[&ino].mime.is_none());
        assert_eq!(handles.observed_mime_bytes, 0);
    }

    #[test]
    fn older_fetch_cannot_rollback_resource_attributes() {
        let started = Instant::now();
        let resource = |ordinal: u8| {
            let age = Duration::from_secs(u64::from(ordinal));
            ObservedResource {
                size: u64::from(ordinal),
                mime: None,
                digest: [ordinal; 32],
                fetched: FetchTime {
                    started: started + age,
                    timestamp: UNIX_EPOCH + age,
                },
                modified: UNIX_EPOCH,
            }
        };
        let mut handles = Handles::default();
        let ino = ROOT + 1;
        handles.observe(ino, resource(0), false);
        let latest = handles.observe(ino, resource(2), false);
        let detached = handles.observe(ino, resource(1), false);
        assert!(detached < latest);
        assert_eq!(handles.observed[&ino].modified, latest);
        assert_eq!(handles.observed[&ino].size, 2);
    }
}
