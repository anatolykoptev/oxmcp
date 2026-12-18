// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
mod cache;
mod catalog_budget;
mod catalog_cache;
mod catalog_result;
mod credential;
mod helper_process;
mod http;
mod live;
mod mcp;
mod policy;
mod search;
mod session;
mod share;
mod stdio;
mod supervisor;
#[cfg(unix)]
mod token;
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
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::cache::{Cache, FetchTime};
use crate::tree::{Kind, MIME, Node};

pub use live::View;
pub use mcp::{is_sha256_hex, matches_response_id};
pub use search::{run as search_script, run_index as search_index};
pub use session::{
    BearerRefusal, SERVER_FLAG, Server, Sessions, apply_default_cache_dir, bearer_refusal,
    has_url_credentials, parse_mount, take_token_env,
};
pub use share::{Caller, ShareUsers, user_name};
pub use stdio::SHUTDOWN_GRACE;
pub use tool::{Descriptor, SearchRow, input as tool_input};

pub const ROOT: u64 = tree::ROOT;
pub const MAX_TOOL_INPUT: usize = 8 * 1024 * 1024;
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound for `--request-timeout`: a typo must not mean "never".
pub const MAX_REQUEST_TIMEOUT: Duration = Duration::from_secs(3600);
/// Upper bound for `--idle-timeout`: one day.
pub const MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(86_400);
/// The option text every mount adapter prints under its own synopsis: one copy, so the
/// adapters cannot drift apart.
pub const MOUNT_OPTIONS_HELP: &str = "\
--cache-dir DIR stores each server's catalog under DIR. A server with a cached catalog
mounts from it without starting and starts on its first tool call or resource read. Without
the option, the mount uses the operating system's cache directory.
--request-timeout SECONDS sets the resource and tool request timeout (default 5 seconds, at most
3600). Within a named server's options it overrides the mount default for that server.
--tool-timeout is a deprecated alias of --request-timeout.
--idle-timeout SECONDS stops a stdio server that the mount started when it has had no tool call or
resource read for that long (at most 86400); the next call starts it again. 0 or no option keeps it
running. Within a named server's options it overrides the mount default for that server. HTTP servers
are never stopped. On macOS a server whose process group runs an application is not stopped, and
its status row says idle-blocked.
--policy-command reads each tool call as JSON on stdin. Exit status 0 allows it.
--policy-timeout SECONDS sets its time limit, up to 300 seconds (default 5).
On macOS, repeat --share-user USER (local name or uid) or --share-group GROUP
(local name or gid) before the mount arguments to grant read, execute and tool-call access.
--bearer-token-file PATH (Linux and macOS) reads the token from a file (mode 0600, owned by the
running user) on every request, so a rotated token needs no remount. Prefer it to
--bearer-token-env: an environment variable is inherited by every child process and readable
through /proc/PID/environ. A server takes at most one of --bearer-token-env, --bearer-token-file
and --bearer-token-command.
Tool filters per server: [--allow-tool PATTERN]... [--deny-tool PATTERN]... [--read-only-tools]
--exclude-tool is a deprecated alias of --deny-tool. A deny pattern that matches no tool is
reported at startup.
In a named mount, --command consumes arguments up to the next --server.";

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

#[cfg(test)]
thread_local! {
    static CAPTURED: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

/// Collect this thread's diagnostics while a test runs (current-thread runtimes only).
#[cfg(test)]
struct Captured;

#[cfg(test)]
impl Captured {
    fn start() -> Self {
        CAPTURED.with(|lines| *lines.borrow_mut() = Some(Vec::new()));
        Self
    }

    fn lines(&self) -> Vec<String> {
        CAPTURED.with(|lines| lines.borrow().clone().unwrap_or_default())
    }
}

#[cfg(test)]
impl Drop for Captured {
    fn drop(&mut self) {
        CAPTURED.with(|lines| *lines.borrow_mut() = None);
    }
}

fn report(args: std::fmt::Arguments<'_>) {
    #[cfg(test)]
    if CAPTURED.with(|lines| {
        lines
            .borrow_mut()
            .as_mut()
            .map(|lines| lines.push(args.to_string()))
            .is_some()
    }) {
        return;
    }
    #[cfg(any(windows, target_os = "macos"))]
    if let Some(sink) = DIAGNOSTIC_SINK.get() {
        sink(format_args!("oxmcp: {args}"));
        return;
    }
    let _ = writeln!(io::stderr().lock(), "oxmcp: {args}");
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
    /// Structured content, which can hold any JSON value.
    Json,
    Error,
    Text,
    /// The `content` array of an MCP result.
    Content,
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

struct InvalidateAfterTool<'a>(&'a Cache);

impl Drop for InvalidateAfterTool<'_> {
    fn drop(&mut self) {
        self.0.clear();
    }
}

/// A frozen MCP namespace with live clients, cached resource reads and open handles.
pub struct Vfs {
    view: Arc<View>,
    supervisors: Vec<Arc<supervisor::Supervisor<session::Live>>>,
    request_timeouts: Vec<Duration>,
    names: Vec<Option<String>>,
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
        let Some((tree, sessions, names)) =
            session::start_servers(servers, options.naming, options.tools, stop).await?
        else {
            return Ok(None);
        };
        let vfs = Self {
            view: Arc::new(View::new(tree)),
            supervisors: sessions.0.clone(),
            request_timeouts: timeouts,
            names,
            handles: Mutex::default(),
            open_budget,
            policy,
            next: AtomicU64::new(1),
            mounted: SystemTime::now(),
        };
        Ok(Some((Arc::new(vfs), sessions)))
    }

    /// Leases the server's link within its request timeout and returns what is left of that
    /// timeout for the request. A waiter that runs out of time drops its lease future; the
    /// start it waited on goes on for the other callers.
    async fn lease(
        &self,
        server: usize,
    ) -> Result<(supervisor::Lease<session::Live>, Duration), String> {
        let timeout = self.request_timeouts[server];
        let expired =
            || format!("request timed out after {timeout:?} while the server was starting");
        let started = tokio::time::Instant::now();
        let lease = tokio::time::timeout(timeout, self.supervisors[server].lease())
            .await
            .map_err(|_| expired())?
            .map_err(|not_running| not_running.to_string())?;
        let left = timeout.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Err(expired());
        }
        Ok((lease, left))
    }

    fn status_bytes(&self) -> Vec<u8> {
        session::render_status(
            self.names
                .iter()
                .zip(&self.supervisors)
                .map(|(name, supervisor)| (name.as_deref(), supervisor.snapshot())),
        )
    }

    /// The catalog as of now. An adapter takes it once per kernel request.
    pub fn view(&self) -> Arc<View> {
        self.view.clone()
    }

    /// Return the server's request timeout for content fetched over MCP.
    #[cfg(target_os = "macos")]
    pub fn fetch_request_timeout(
        &self,
        view: &View,
        ino: u64,
    ) -> Result<Option<Duration>, FsError> {
        let node = view.node(ino)?;
        Ok(
            matches!(node.entry.kind, Kind::Resource(_))
                .then(|| self.request_timeouts[node.server]),
        )
    }

    pub fn lookup(&self, view: &View, parent: u64, name: &OsStr) -> Result<Attr, FsError> {
        let dir = view.node(parent)?;
        if FileKind::of(dir) != FileKind::Directory {
            return Err(FsError::NotDirectory);
        }
        let ino = match name.to_str() {
            Some(".") => parent,
            Some("..") => dir.parent,
            Some(name) => view.child(dir, name).ok_or(FsError::NotFound)?,
            None => return Err(FsError::NotFound),
        };
        self.attr(view, ino, None)
    }

    pub fn attr(&self, view: &View, ino: u64, fh: Option<u64>) -> Result<Attr, FsError> {
        let node = view.node(ino)?;
        let (perm, size, modified) = match &node.entry.kind {
            Kind::Directory => (0o500, 0, self.mounted),
            Kind::Tool(tool) => (0o500, tool.executable.image.len() as u64, self.mounted),
            Kind::Search(executable) => (0o500, executable.image.len() as u64, self.mounted),
            Kind::Resource(_) | Kind::Status => {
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
                    .unwrap_or_else(|| {
                        let size = match node.entry.kind {
                            Kind::Status => self.status_bytes().len() as u64,
                            _ => node.entry.size,
                        };
                        (size, self.mounted)
                    });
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

    pub async fn open(&self, view: &View, ino: u64) -> Result<Opened, FsError> {
        let node = view.node(ino)?;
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
            Kind::Status => {
                let bytes = self.status_bytes();
                let digest = Sha256::digest(&bytes).into();
                (
                    bytes.into(),
                    Some((Some("text/plain".into()), digest, FetchTime::now())),
                )
            }
            Kind::Resource(resource) => {
                let (lease, budget) = match self.lease(node.server).await {
                    Ok(leased) => leased,
                    Err(error) => {
                        report(format_args!("{error}"));
                        return Err(FsError::Io);
                    }
                };
                let data = lease
                    .cache()
                    .read(lease.client(), resource, budget)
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

    pub fn read(
        &self,
        _view: &View,
        ino: u64,
        fh: u64,
        offset: u64,
        size: u32,
    ) -> Result<ReadBytes, FsError> {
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

    pub fn getxattr<'v>(
        &self,
        view: &'v View,
        ino: u64,
        name: &OsStr,
    ) -> Result<Cow<'v, [u8]>, FsError> {
        let node = view.node(ino)?;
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

    pub fn listxattr(&self, view: &View, ino: u64) -> Result<Vec<&'static str>, FsError> {
        let node = view.node(ino)?;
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

    /// Return the immutable descriptor of an open executable tool or search file.
    pub fn open_descriptor(&self, view: &View, ino: u64, fh: u64) -> Result<Arc<[u8]>, FsError> {
        let executable = match &view.node(ino)?.entry.kind {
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

    pub fn validate_tool(&self, view: &View, ino: u64, fh: u64) -> Result<(), FsError> {
        if !matches!(
            view.node(ino).map(|node| &node.entry.kind),
            Ok(Kind::Tool(_))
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
        view: &View,
        ino: u64,
        fh: u64,
        arguments: Map<String, Value>,
    ) -> Result<ToolOutput, FsError> {
        self.invoke_output(view, ino, fh, arguments, None).await
    }

    /// Invoke an open tool and send MCP cancellation when the adapter closes its handle.
    pub async fn invoke_cancellable(
        &self,
        view: &View,
        ino: u64,
        fh: u64,
        arguments: Map<String, Value>,
        cancelled: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<ToolOutput, FsError> {
        self.invoke_output(view, ino, fh, arguments, Some(cancelled))
            .await
    }

    /// Serialize the result into the supplied writer. The argument reservation
    /// follows the transport's request until the transport drops it. `caller` is
    /// the local user the call came from, reported to the policy command.
    #[allow(clippy::too_many_arguments)]
    pub async fn invoke_cancellable_into<W: Write + Send + 'static>(
        &self,
        view: &View,
        ino: u64,
        fh: u64,
        arguments: Map<String, Value>,
        cancelled: tokio::sync::oneshot::Receiver<()>,
        reservation: Option<OwnedSemaphorePermit>,
        writer: W,
        caller: Option<Caller>,
    ) -> Result<(W, Result<ToolStatus, serde_json::Error>), FsError> {
        self.invoke_inner(
            view,
            ino,
            fh,
            arguments,
            Some(cancelled),
            reservation,
            writer,
            caller,
        )
        .await?
        .map_err(|_| FsError::Io)
    }

    async fn invoke_output(
        &self,
        view: &View,
        ino: u64,
        fh: u64,
        arguments: Map<String, Value>,
        cancelled: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Result<ToolOutput, FsError> {
        // Keep serde_json::to_vec's initial capacity for callers that budget it.
        const INITIAL_OUTPUT_CAPACITY: usize = 128;
        let error = match self
            .invoke_inner(
                view,
                ino,
                fh,
                arguments,
                cancelled,
                None,
                Vec::with_capacity(INITIAL_OUTPUT_CAPACITY),
                None,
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

    #[allow(clippy::too_many_arguments)]
    async fn invoke_inner<W: Write + Send + 'static>(
        &self,
        view: &View,
        ino: u64,
        fh: u64,
        arguments: Map<String, Value>,
        mut cancelled: Option<tokio::sync::oneshot::Receiver<()>>,
        reservation: Option<OwnedSemaphorePermit>,
        mut writer: W,
        caller: Option<Caller>,
    ) -> Result<Result<mcp::WrittenToolOutput<W>, tokio::task::JoinError>, FsError> {
        self.validate_tool(view, ino, fh)?;
        let node = view.node(ino)?;
        let Kind::Tool(tool) = &node.entry.kind else {
            return Err(FsError::NotTool);
        };
        let closed = async {
            if let Some(cancelled) = &mut cancelled {
                let _ = cancelled.await;
            } else {
                std::future::pending().await
            }
        };
        // The policy decides before the server is started, and a closed handle ends the wait for
        // a start without cancelling it: the start is shared with every other caller.
        let acquired = async {
            if let Some(policy) = &self.policy
                && let Err(reason) = policy
                    .check(node.server, &tool.name, &arguments, caller.as_ref())
                    .await
            {
                return Err(format!("denied by policy: {reason}"));
            }
            self.lease(node.server).await
        };
        let acquired = tokio::select! {
            biased;
            _ = closed => Err("tool handle closed".to_owned()),
            acquired = acquired => acquired,
        };
        let lease = match acquired {
            Ok(leased) => leased,
            Err(error) => {
                let status = mcp::write_call_error(&mut writer, error).map(|()| ToolStatus::Error);
                return Ok(Ok((writer, status)));
            }
        };
        let (lease, budget) = lease;
        // A failed or cancelled invocation may still have changed remote state.
        let _invalidate = InvalidateAfterTool(lease.cache());
        Ok(mcp::call(
            lease.client(),
            &tool.name,
            arguments,
            budget,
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

    use crate::supervisor::Link as _;

    use super::*;

    // Mutation: set MAX_REQUEST_TIMEOUT to Duration::from_secs(7200) and this goes RED.
    #[test]
    fn mount_options_help_names_the_timeout_constants() {
        let default = DEFAULT_REQUEST_TIMEOUT.as_secs();
        let max = MAX_REQUEST_TIMEOUT.as_secs();
        let idle = MAX_IDLE_TIMEOUT.as_secs();
        assert!(MOUNT_OPTIONS_HELP.contains(&format!("default {default} seconds")));
        assert!(MOUNT_OPTIONS_HELP.contains(&format!("at most\n{max}).")));
        assert!(MOUNT_OPTIONS_HELP.contains(&format!("(at most {idle});")));
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
        let readme = std::fs::read_to_string(format!("{root}/README.md")).unwrap();
        assert!(readme.contains(&format!("Default {default}, at most {max}.")));
        assert!(readme.contains(&format!("Default 0 (never), at most {idle}.")));
        let linux = std::fs::read_to_string(format!("{root}/docs/linux.md")).unwrap();
        assert!(linux.contains(&format!("The default is {default} seconds, fractional values are accepted and the most is {max};")));
        assert!(linux.contains(&format!(
            "the most is {idle}, and 0 or no option never stops it"
        )));
    }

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

    fn fixture_args(extra: &[&str]) -> Vec<std::ffi::OsString> {
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let mut args: Vec<std::ffi::OsString> = ["stdio://", "/mount"].map(Into::into).into();
        args.extend(extra.iter().map(std::ffi::OsString::from));
        args.extend([
            "--".into(),
            "python3".into(),
            fixture.into(),
            "--modern".into(),
        ]);
        args
    }

    async fn read_all(vfs: &Vfs, ino: u64) -> Vec<u8> {
        let view = vfs.view();
        let opened = vfs.open(&view, ino).await.unwrap();
        let bytes = vfs.read(&view, ino, opened.fh, 0, u32::MAX).unwrap();
        bytes.as_ref().to_vec()
    }

    #[tokio::test]
    async fn excluded_tool_cannot_be_looked_up_opened_listed_or_invoked() {
        let args = fixture_args(&["--exclude-tool", "rpc_error", "--exclude-tool", "lookup"]);
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, MountOptions::posix("oxmcp-tool"), None)
            .await
            .unwrap();
        let view = vfs.view();
        let tools = vfs.lookup(&view, ROOT, OsStr::new("tools")).unwrap().ino;
        for name in ["rpc_error", "lookup"] {
            assert_eq!(
                vfs.lookup(&view, tools, OsStr::new(name)).err(),
                Some(FsError::NotFound)
            );
        }
        let listed: Vec<_> = view
            .readdir(tools, 0)
            .unwrap()
            .map(|entry| entry.name.to_owned())
            .collect();
        assert!(
            !listed.iter().any(|n| n == "rpc_error" || n == "lookup"),
            "{listed:?}"
        );
        // Invocation resolves an inode to its tool, and an excluded tool has no inode.
        // The kept tools still work end to end through the same path.
        let kept = vfs
            .lookup(&view, tools, OsStr::new("do_stuff"))
            .unwrap()
            .ino;
        let opened = vfs.open(&view, kept).await.unwrap();
        let output = vfs
            .invoke(&view, kept, opened.fh, Map::new())
            .await
            .unwrap();
        assert_ne!(output.status, ToolStatus::Error);
        // The search index is built from the same tree, so it cannot advertise them either.
        let search = vfs.lookup(&view, ROOT, OsStr::new("search")).unwrap().ino;
        let script = String::from_utf8(read_all(&vfs, search).await).unwrap();
        assert!(script.contains("do_stuff"));
        assert!(
            !script.contains("rpc_error"),
            "search index lists an excluded tool"
        );
        sessions.shutdown().await.unwrap();
    }

    fn two_servers_args(down_first: bool) -> Vec<std::ffi::OsString> {
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let good: Vec<std::ffi::OsString> =
            ["--server", "good", "stdio://", "--command", "python3"]
                .iter()
                .map(Into::into)
                .chain([fixture.into_os_string(), "--modern".into()])
                .collect();
        let down: Vec<std::ffi::OsString> = [
            "--server",
            "down",
            "stdio://",
            "--command",
            "/nonexistent/oxmcp-test-server",
        ]
        .iter()
        .map(Into::into)
        .collect();
        let mut args = vec!["/mount".into()];
        let (first, second) = if down_first {
            (down, good)
        } else {
            (good, down)
        };
        args.extend(first);
        args.extend(second);
        args
    }

    fn listing(view: &View, dir: u64) -> Vec<String> {
        view.readdir(dir, 0)
            .unwrap()
            .map(|entry| entry.name.to_owned())
            .collect()
    }

    #[tokio::test]
    async fn a_failed_server_leaves_the_others_mounted() {
        for down_first in [false, true] {
            let (_, servers, _, _) = parse_mount(&two_servers_args(down_first)).unwrap();
            let (vfs, sessions) = Vfs::connect(servers, MountOptions::posix("oxmcp-tool"), None)
                .await
                .expect("a failed server must not fail the mount");
            let view = vfs.view();
            let good = vfs.lookup(&view, ROOT, OsStr::new("good")).unwrap().ino;
            let tools = vfs.lookup(&view, good, OsStr::new("tools")).unwrap().ino;
            let tool = vfs
                .lookup(&view, tools, OsStr::new("do_stuff"))
                .unwrap()
                .ino;
            let opened = vfs.open(&view, tool).await.unwrap();
            let output = vfs
                .invoke(&view, tool, opened.fh, Map::new())
                .await
                .unwrap();
            assert_ne!(output.status, ToolStatus::Error);
            let down = vfs.lookup(&view, ROOT, OsStr::new("down")).unwrap().ino;
            assert_eq!(listing(&view, down), [".", ".."]);
            let status = vfs.lookup(&view, ROOT, OsStr::new("status")).unwrap().ino;
            let text = String::from_utf8(read_all(&vfs, status).await).unwrap();
            let mut lines: Vec<Vec<&str>> =
                text.lines().map(|l| l.splitn(4, '\t').collect()).collect();
            lines.sort();
            assert_eq!(lines.len(), 2, "{text}");
            assert_eq!(lines[0][..2], ["down", "failed"], "{text}");
            assert!(lines[0][3].starts_with("connecting to down: "), "{text}");
            assert_eq!(lines[1][..2], ["good", "ready"], "{text}");
            assert_eq!(lines[1][3], "", "{text}");
            sessions.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_single_failed_server_still_mounts_with_a_status_file() {
        let args: Vec<std::ffi::OsString> =
            ["stdio://", "/mount", "--", "/nonexistent/oxmcp-test-server"]
                .map(Into::into)
                .into();
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, MountOptions::posix("oxmcp-tool"), None)
            .await
            .expect("a failed server must not fail the mount");
        let view = vfs.view();
        assert_eq!(listing(&view, ROOT), [".", "..", "search", "status"]);
        let status = vfs.lookup(&view, ROOT, OsStr::new("status")).unwrap().ino;
        let text = String::from_utf8(read_all(&vfs, status).await).unwrap();
        let fields: Vec<_> = text.trim_end().splitn(4, '\t').collect();
        assert_eq!(fields[..2], ["-", "failed"], "{text}");
        assert!(
            fields[3].starts_with("connecting to MCP server: "),
            "{text}"
        );
        sessions.shutdown().await.unwrap();
    }

    pub(crate) fn cached_fixture_args(
        cache: &std::path::Path,
        marker: &std::path::Path,
        extra: &str,
    ) -> Vec<std::ffi::OsString> {
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let script =
            format!("if [ -e \"$1\" ]; then exit 1; fi; exec python3 \"$2\" --modern{extra}");
        [
            OsStr::new("--cache-dir"),
            cache.as_os_str(),
            OsStr::new("stdio://"),
            OsStr::new("/mount"),
            OsStr::new("--"),
            OsStr::new("sh"),
            OsStr::new("-c"),
            OsStr::new(script.as_str()),
            OsStr::new("sh"),
            marker.as_os_str(),
            fixture.as_os_str(),
        ]
        .into_iter()
        .map(Into::into)
        .collect()
    }

    // A stdio fixture behind a wrapper that exits 1 while the marker file exists:
    // the mount succeeds before it and fails after it. `extra` keeps two
    // definitions apart in the cache key.
    #[tokio::test]
    async fn a_failed_server_mounts_from_its_catalog_cache() {
        let cache = tempfile::tempdir().unwrap();
        let marker = cache.path().join("fail");
        let args = cached_fixture_args(cache.path(), &marker, "");
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, MountOptions::posix("oxmcp-tool"), None)
            .await
            .expect("a fresh cache must not fail the mount");
        let view = vfs.view();
        let tools = vfs.lookup(&view, ROOT, OsStr::new("tools")).unwrap().ino;
        assert!(vfs.lookup(&view, tools, OsStr::new("do_stuff")).is_ok());
        sessions.shutdown().await.unwrap();
        std::fs::write(&marker, b"").unwrap();
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, MountOptions::posix("oxmcp-tool"), None)
            .await
            .expect("a failed server must not fail the mount");
        let view = vfs.view();
        let tools = vfs.lookup(&view, ROOT, OsStr::new("tools")).unwrap().ino;
        let tool = vfs
            .lookup(&view, tools, OsStr::new("do_stuff"))
            .unwrap()
            .ino;
        let cold = status_fields(&vfs).await;
        assert_eq!((cold[0].as_str(), cold[1].as_str()), ("-", "cold"));
        assert_eq!(cold[3], "");
        let opened = vfs.open(&view, tool).await.unwrap();
        let output = vfs
            .invoke(&view, tool, opened.fh, Map::new())
            .await
            .unwrap();
        assert_eq!(output.status, ToolStatus::Error);
        let message = error_message(&output);
        assert!(
            message.starts_with("server not running: connecting to MCP server: "),
            "{message}"
        );
        let failed = status_fields(&vfs).await;
        assert_eq!((failed[0].as_str(), failed[1].as_str()), ("-", "failed"));
        assert!(
            failed[3].starts_with("connecting to MCP server: "),
            "{failed:?}"
        );
        sessions.shutdown().await.unwrap();
    }

    async fn status_fields(vfs: &Vfs) -> Vec<String> {
        let view = vfs.view();
        let status = vfs.lookup(&view, ROOT, OsStr::new("status")).unwrap().ino;
        let text = String::from_utf8(read_all(vfs, status).await).unwrap();
        text.strip_suffix('\n')
            .expect("a status line ends with a newline")
            .splitn(4, '\t')
            .map(str::to_owned)
            .collect()
    }

    fn error_message(output: &ToolOutput) -> String {
        let body: Value = serde_json::from_slice(&output.bytes).unwrap();
        body["error"]["message"]
            .as_str()
            .expect("an error message")
            .to_owned()
    }

    async fn call_do_stuff(vfs: &Vfs) -> ToolOutput {
        let view = vfs.view();
        let tools = vfs.lookup(&view, ROOT, OsStr::new("tools")).unwrap().ino;
        let tool = vfs
            .lookup(&view, tools, OsStr::new("do_stuff"))
            .unwrap()
            .ino;
        let opened = vfs.open(&view, tool).await.unwrap();
        vfs.invoke(&view, tool, opened.fh, Map::new())
            .await
            .unwrap()
    }

    fn logged(log: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(log)
            .expect("the request log is readable")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn handshakes(log: &std::path::Path) -> usize {
        logged(log)
            .iter()
            .filter(|method| matches!(method.as_str(), "initialize" | "server/discover"))
            .count()
    }

    async fn mount(args: &[std::ffi::OsString]) -> (Arc<Vfs>, Sessions) {
        let (_, servers, request_timeout, _) = parse_mount(args).unwrap();
        let mut options = MountOptions::posix("oxmcp-tool");
        options.request_timeout = request_timeout;
        Vfs::connect(servers, options, None)
            .await
            .expect("a cached server must not fail the mount")
    }

    // Mounts once so the catalog cache holds the server, and returns the handshake lines that
    // mount logged. The log is empty again when this returns.
    async fn populate(args: &[std::ffi::OsString], log: &std::path::Path) -> usize {
        let (_vfs, sessions) = mount(args).await;
        sessions.shutdown().await.unwrap();
        let handshake = handshakes(log);
        assert!(handshake > 0, "{:?}", logged(log));
        std::fs::write(log, b"").unwrap();
        handshake
    }

    #[tokio::test]
    async fn nothing_starts_at_mount_when_cached() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, log) = (dir.path().join("fail"), dir.path().join("log"));
        let extra = format!(" --request-log {}", log.display());
        let args = cached_fixture_args(dir.path(), &marker, &extra);
        let handshake = populate(&args, &log).await;

        let (vfs, sessions) = mount(&args).await;
        let view = vfs.view();
        let tools = vfs.lookup(&view, ROOT, OsStr::new("tools")).unwrap().ino;
        assert!(listing(&view, tools).contains(&"do_stuff".to_owned()));
        let tool = vfs
            .lookup(&view, tools, OsStr::new("do_stuff"))
            .unwrap()
            .ino;
        assert!(!read_all(&vfs, tool).await.is_empty());
        let cold = status_fields(&vfs).await;
        assert_eq!(
            (cold[0].as_str(), cold[1].as_str(), cold[3].as_str()),
            ("-", "cold", "")
        );
        assert_eq!(logged(&log), Vec::<String>::new());

        let output = call_do_stuff(&vfs).await;
        assert_ne!(output.status, ToolStatus::Error);
        assert_eq!(handshakes(&log), handshake);
        assert_eq!(status_fields(&vfs).await[1], "ready");
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_first_calls_start_one_server() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, log) = (dir.path().join("fail"), dir.path().join("log"));
        let extra = format!(" --request-log {}", log.display());
        let args = cached_fixture_args(dir.path(), &marker, &extra);
        let handshake = populate(&args, &log).await;

        let (vfs, sessions) = mount(&args).await;
        let outputs = futures::future::join_all((0..8).map(|_| call_do_stuff(vfs.as_ref()))).await;
        assert_eq!(outputs.len(), 8);
        assert!(
            outputs
                .iter()
                .all(|output| output.status != ToolStatus::Error)
        );
        assert_eq!(handshakes(&log), handshake);
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_denied_call_does_not_start_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, log) = (dir.path().join("fail"), dir.path().join("log"));
        let extra = format!(" --request-log {}", log.display());
        let args = cached_fixture_args(dir.path(), &marker, &extra);
        populate(&args, &log).await;

        let mut denying: Vec<std::ffi::OsString> = ["--policy-command", "/usr/bin/false"]
            .map(Into::into)
            .into();
        denying.extend(args);
        let (vfs, sessions) = mount(&denying).await;
        let output = call_do_stuff(&vfs).await;
        assert_eq!(output.status, ToolStatus::Error);
        let message = error_message(&output);
        assert!(message.starts_with("denied by policy: "), "{message}");
        assert_eq!(logged(&log), Vec::<String>::new());
        assert_eq!(status_fields(&vfs).await[1], "cold");
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_start_is_retried_on_the_next_call() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, log) = (dir.path().join("fail"), dir.path().join("log"));
        let extra = format!(" --request-log {}", log.display());
        let args = cached_fixture_args(dir.path(), &marker, &extra);
        populate(&args, &log).await;

        std::fs::write(&marker, b"").unwrap();
        let (vfs, sessions) = mount(&args).await;
        let output = call_do_stuff(&vfs).await;
        assert_eq!(output.status, ToolStatus::Error);
        let message = error_message(&output);
        assert!(
            message.starts_with("server not running: connecting to MCP server: "),
            "{message}"
        );
        assert_eq!(status_fields(&vfs).await[1], "failed");

        std::fs::remove_file(&marker).unwrap();
        let output = call_do_stuff(&vfs).await;
        assert_ne!(output.status, ToolStatus::Error);
        assert_eq!(status_fields(&vfs).await[1], "ready");
        sessions.shutdown().await.unwrap();
    }

    // The server waits on a named pipe before it starts, so a start stays in flight until the
    // test writes to the pipe.
    #[cfg(unix)]
    fn gated_fixture_args(
        cache: &std::path::Path,
        gate: &std::path::Path,
        extra: &str,
    ) -> Vec<std::ffi::OsString> {
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let script = format!("cat \"$1\" > /dev/null; exec python3 \"$2\" --modern{extra}");
        [
            OsStr::new("--cache-dir"),
            cache.as_os_str(),
            OsStr::new("stdio://"),
            OsStr::new("/mount"),
            OsStr::new("--"),
            OsStr::new("sh"),
            OsStr::new("-c"),
            OsStr::new(script.as_str()),
            OsStr::new("sh"),
            gate.as_os_str(),
            fixture.as_os_str(),
        ]
        .into_iter()
        .map(Into::into)
        .collect()
    }

    #[cfg(unix)]
    fn open_gate(gate: &std::path::Path) -> tokio::process::Child {
        // A failed start can leave the pipe without a reader. Drop the writer with the test
        // so runtime shutdown never waits for a blocking open.
        tokio::process::Command::new("sh")
            .args(["-c", r#": > "$1""#, "sh"])
            .arg(gate)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    // Mutation: await the lease outside the select over the closed handle -> the first
    // `now_or_never` after the cancel returns None.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_closed_handle_ends_the_wait_for_a_start_without_cancelling_it() {
        use futures::FutureExt as _;
        let dir = tempfile::tempdir().unwrap();
        let (gate, log) = (dir.path().join("gate"), dir.path().join("log"));
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&gate)
                .status()
                .unwrap()
                .success()
        );
        let extra = format!(" --request-log {}", log.display());
        let args = gated_fixture_args(dir.path(), &gate, &extra);
        let mut release = open_gate(&gate);
        let handshake = populate(&args, &log).await;
        assert!(release.wait().await.unwrap().success());

        let (vfs, sessions) = mount(&args).await;
        let view = vfs.view();
        let tools = vfs.lookup(&view, ROOT, OsStr::new("tools")).unwrap().ino;
        let tool = vfs
            .lookup(&view, tools, OsStr::new("do_stuff"))
            .unwrap()
            .ino;
        let opened = vfs.open(&view, tool).await.unwrap();
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        let mut first =
            Box::pin(vfs.invoke_cancellable(&view, tool, opened.fh, Map::new(), cancelled));
        assert!(first.as_mut().now_or_never().is_none());
        assert_eq!(status_fields(&vfs).await[1], "starting");
        cancel.send(()).unwrap();
        let output = first
            .as_mut()
            .now_or_never()
            .expect("a closed handle must not wait for the start")
            .unwrap();
        assert_eq!(output.status, ToolStatus::Error);
        assert_eq!(error_message(&output), "tool handle closed");
        assert_eq!(status_fields(&vfs).await[1], "starting");

        let mut release = open_gate(&gate);
        let output = call_do_stuff(&vfs).await;
        assert_ne!(output.status, ToolStatus::Error);
        assert!(release.wait().await.unwrap().success());
        assert_eq!(handshakes(&log), handshake);
        let calls = logged(&log)
            .iter()
            .filter(|method| *method == "tools/call")
            .count();
        assert_eq!(calls, 1);
        assert_eq!(status_fields(&vfs).await[1], "ready");
        sessions.shutdown().await.unwrap();
    }

    fn resource_ino(vfs: &Vfs) -> u64 {
        let view = vfs.view();
        ["resources", "foo", "a", "b", "c"]
            .into_iter()
            .fold(ROOT, |dir, name| {
                vfs.lookup(&view, dir, OsStr::new(name)).unwrap().ino
            })
    }

    #[tokio::test]
    async fn a_resource_read_can_be_the_first_operation() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, log) = (dir.path().join("fail"), dir.path().join("log"));
        let extra = format!(" --request-log {}", log.display());
        let args = cached_fixture_args(dir.path(), &marker, &extra);
        let handshake = populate(&args, &log).await;

        let (vfs, sessions) = mount(&args).await;
        let ino = resource_ino(&vfs);
        assert_eq!(logged(&log), Vec::<String>::new());
        assert_eq!(read_all(&vfs, ino).await, b"foo://a/b/c\n");
        assert_eq!(handshakes(&log), handshake);
        assert_eq!(status_fields(&vfs).await[1], "ready");
        sessions.shutdown().await.unwrap();
    }

    // The first call waits on the start inside its request timeout and the request gets what
    // is left. Mutation: await the lease outside `tokio::time::timeout` in `Vfs::lease` -> the
    // outer 30 second limit expires.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_request_timeout_covers_the_wait_for_a_start() {
        let dir = tempfile::tempdir().unwrap();
        let (gate, log) = (dir.path().join("gate"), dir.path().join("log"));
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&gate)
                .status()
                .unwrap()
                .success()
        );
        let extra = format!(" --request-log {}", log.display());
        let mut args: Vec<std::ffi::OsString> = ["--request-timeout", "2"].map(Into::into).into();
        args.extend(gated_fixture_args(dir.path(), &gate, &extra));
        let mut release = open_gate(&gate);
        let handshake = populate(&args, &log).await;
        assert!(release.wait().await.unwrap().success());

        let (vfs, sessions) = mount(&args).await;
        let ino = resource_ino(&vfs);
        let view = vfs.view();
        let (output, opened) = tokio::time::timeout(Duration::from_secs(30), async {
            futures::join!(call_do_stuff(&vfs), vfs.open(&view, ino))
        })
        .await
        .expect("the request timeout must end the wait for the start");
        assert_eq!(output.status, ToolStatus::Error);
        assert_eq!(
            error_message(&output),
            "request timed out after 2s while the server was starting"
        );
        assert_eq!(opened.err(), Some(FsError::Io));
        assert_eq!(status_fields(&vfs).await[1], "starting");

        let mut release = open_gate(&gate);
        let output = call_do_stuff(&vfs).await;
        assert_ne!(output.status, ToolStatus::Error);
        assert!(release.wait().await.unwrap().success());
        assert_eq!(handshakes(&log), handshake);
        assert_eq!(status_fields(&vfs).await[1], "ready");
        sessions.shutdown().await.unwrap();
    }

    // The idle stop acts on a real process group and a real clock, so the live tests below use
    // one second of idle time instead of the paused clock.
    #[cfg(unix)]
    fn idle_args(dir: &std::path::Path, extra: &str) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = ["--idle-timeout", "1"].map(Into::into).into();
        args.extend(cached_fixture_args(dir, &dir.join("fail"), extra));
        args
    }

    // The fixture writes the PID of the child it spawned next to its exit marker.
    #[cfg(unix)]
    fn child_pid(exit_marker: &std::path::Path) -> libc::pid_t {
        std::fs::read_to_string(format!("{}.child", exit_marker.display()))
            .expect("the fixture spawned a child")
            .parse()
            .unwrap()
    }

    // A killed child whose parent is gone stays a zombie until init reaps it, and a zombie
    // still answers signal 0.
    #[cfg(unix)]
    fn running(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        if unsafe { libc::kill(pid, 0) } != 0 {
            let error = std::io::Error::last_os_error();
            assert_eq!(
                error.raw_os_error(),
                Some(libc::ESRCH),
                "probing {pid}: {error}"
            );
            return false;
        }
        #[cfg(target_os = "linux")]
        let state = proc_state(std::fs::read_to_string(format!("/proc/{pid}/stat")), pid);
        #[cfg(not(target_os = "linux"))]
        let state = ps_state(
            std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output(),
            pid,
        );
        state.is_some_and(|state| !state.starts_with('Z'))
    }

    // The state letter of `/proc/PID/stat`, or None when the process left between the signal and
    // the read. Any other failure is not an answer.
    #[cfg(target_os = "linux")]
    fn proc_state(stat: std::io::Result<String>, pid: libc::pid_t) -> Option<String> {
        let stat = match stat {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => panic!("reading /proc/{pid}/stat: {error}"),
        };
        let (_, fields) = stat
            .rsplit_once(") ")
            .unwrap_or_else(|| panic!("unparsable /proc/{pid}/stat: {stat:?}"));
        Some(fields.to_owned())
    }

    // The state column of `ps -p PID`, or None when ps found no such process (empty output, exit
    // status 1). Any other failure is not an answer.
    #[cfg(all(unix, not(target_os = "linux")))]
    fn ps_state(output: std::io::Result<std::process::Output>, pid: libc::pid_t) -> Option<String> {
        let output = output.unwrap_or_else(|error| panic!("running ps for {pid}: {error}"));
        let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if state.is_empty() {
            assert!(
                output.status.code() == Some(1) && output.stderr.is_empty(),
                "ps for {pid}: {output:?}"
            );
            return None;
        }
        assert!(output.status.success(), "ps for {pid}: {output:?}");
        Some(state)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn running_tells_a_live_process_from_a_zombie_and_a_reaped_one() {
        use std::os::unix::process::CommandExt as _;

        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let group = stdio::process_group::ProcessGroup::new(pid);
        assert!(running(pid as libc::pid_t));
        child.kill().unwrap();
        // The group waits for the exit without reaping, which leaves a zombie.
        group.wait_for_exit().await.unwrap();
        drop(group);
        assert!(!running(pid as libc::pid_t));
        child.wait().unwrap();
        assert!(!running(pid as libc::pid_t));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_proc_stat_gives_the_state_after_the_last_command_name_parenthesis() {
        let state = |stat: &str| proc_state(Ok(stat.to_owned()), 7);
        assert_eq!(state("7 (a) b) Z 1 2").as_deref(), Some("Z 1 2"));
        assert_eq!(
            proc_state(Err(std::io::ErrorKind::NotFound.into()), 7),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[should_panic(expected = "reading /proc/7/stat: permission denied")]
    fn a_proc_read_that_fails_is_not_a_missing_process() {
        proc_state(Err(std::io::ErrorKind::PermissionDenied.into()), 7);
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    #[test]
    #[should_panic(expected = "ps for 7")]
    fn a_ps_that_fails_is_not_a_missing_process() {
        use std::os::unix::process::ExitStatusExt as _;
        ps_state(
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(2 << 8),
                stdout: Vec::new(),
                stderr: b"ps: illegal option".to_vec(),
            }),
            7,
        );
    }

    #[cfg(unix)]
    async fn gone(pid: libc::pid_t) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while running(pid) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the child is still running");
    }

    #[cfg(unix)]
    async fn idle_decision(vfs: &Vfs) {
        tokio::time::timeout(Duration::from_secs(10), vfs.supervisors[0].decided())
            .await
            .expect("the reaper made no decision");
    }

    // The reaper wall needs a real process group, so this test cannot use the paused clock.
    // The fixture's own interpreter can be `Python.app`, so the row names whichever bundle the
    // listing finds first. Mutation: skip the `idle_hold` check in `State::reap_step` -> the
    // status row reads `cold` and the child is killed.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn an_app_bundle_in_the_group_blocks_the_idle_stop() {
        let dir = tempfile::tempdir().unwrap();
        let fake = crate::stdio::process_group::fake_app(dir.path());
        let exited = dir.path().join("exited");
        let extra = format!(
            " --exit-marker {} --spawn-child {} 600",
            exited.display(),
            fake.display()
        );

        let (vfs, sessions) = mount(&idle_args(dir.path(), &extra)).await;
        let pid = child_pid(&exited);
        idle_decision(&vfs).await;

        let status = status_fields(&vfs).await;
        assert_eq!(status[1], "ready");
        assert!(
            status[3].starts_with("idle-blocked: ") && status[3].ends_with(".app"),
            "{status:?}"
        );
        assert!(running(pid));
        sessions.shutdown().await.unwrap();
        gone(pid).await;
    }

    // Linux only: on macOS the fixture's own interpreter is usually `Python.app`, which the
    // reaper wall keeps running.
    // Mutation: spawn the stdio server without its own process group on Linux, or drop
    // `group.terminate()` from `StdioTransport::close` -> the child survives the idle stop.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_idle_stop_kills_grandchildren_on_linux() {
        let dir = tempfile::tempdir().unwrap();
        let exited = dir.path().join("exited");
        let extra = format!(
            " --exit-marker {} --spawn-child /bin/sleep 600",
            exited.display()
        );

        let (vfs, sessions) = mount(&idle_args(dir.path(), &extra)).await;
        let pid = child_pid(&exited);
        assert!(running(pid));
        idle_decision(&vfs).await;

        assert_eq!(status_fields(&vfs).await[1], "cold");
        gone(pid).await;
        sessions.shutdown().await.unwrap();
    }

    // A shell that starts a grandchild and records its PID, then exits when its input closes.
    // Returns the grandchild's PID once the transport is closed.
    #[cfg(unix)]
    async fn close_a_server_with_a_grandchild(idle_stop: bool) -> libc::pid_t {
        use rmcp::transport::Transport as _;

        let dir = tempfile::tempdir().unwrap();
        let recorded = dir.path().join("grandchild");
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", r#"sleep 600 & echo $! > "$0"; read line"#])
            .arg(&recorded);
        let mut transport = crate::stdio::StdioTransport::spawn(command, idle_stop).unwrap();
        let pid = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&recorded)
                    && let Ok(pid) = text.trim().parse()
                {
                    return pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the server never recorded its grandchild");
        assert!(running(pid));
        transport.close().await.unwrap();
        pid
    }

    // Mutation: do not give the server a process group when `idle_stop` is set, or drop
    // `group.terminate()` from `StdioTransport::close` -> the grandchild survives.
    #[cfg(unix)]
    #[tokio::test]
    async fn closing_a_server_with_an_idle_stop_kills_its_grandchildren() {
        gone(close_a_server_with_a_grandchild(true).await).await;
    }

    // Mutation: spawn the server in its own group without an idle stop on Linux -> the
    // grandchild is killed with the server.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn closing_a_server_without_an_idle_stop_leaves_its_grandchildren_on_linux() {
        let pid = close_a_server_with_a_grandchild(false).await;
        assert!(running(pid));
        // SAFETY: the PID is the sleep this test started and still holds.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        gone(pid).await;
    }

    // Mutation: pass `true` to `StdioTransport::spawn` from `Connector::open`, or read the raw
    // `idle_timeout` field there -> unmounting kills the grandchild although the timeout is 0.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn unmounting_with_a_zero_idle_timeout_leaves_the_servers_children_on_linux() {
        let dir = tempfile::tempdir().unwrap();
        let exited = dir.path().join("exited");
        let extra = format!(
            " --exit-marker {} --spawn-child /bin/sleep 600",
            exited.display()
        );
        let mut args: Vec<std::ffi::OsString> = ["--idle-timeout", "0"].map(Into::into).into();
        args.extend(cached_fixture_args(
            dir.path(),
            &dir.path().join("fail"),
            &extra,
        ));

        let (_vfs, sessions) = mount(&args).await;
        let pid = child_pid(&exited);
        sessions.shutdown().await.unwrap();

        assert!(running(pid));
        // SAFETY: the PID is the sleep this test started and still holds.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        gone(pid).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_idle_server_restarts_on_the_next_call() {
        let dir = tempfile::tempdir().unwrap();
        let exited = dir.path().join("exited");
        let extra = format!(
            " --exit-marker {} --spawn-child /bin/sleep 600",
            exited.display()
        );

        let (vfs, sessions) = mount(&idle_args(dir.path(), &extra)).await;
        let first = child_pid(&exited);
        idle_decision(&vfs).await;
        assert_eq!(status_fields(&vfs).await[1], "cold");
        assert!(exited.exists());

        let output = call_do_stuff(&vfs).await;
        assert_ne!(output.status, ToolStatus::Error);
        assert_eq!(status_fields(&vfs).await[1], "ready");
        let second = child_pid(&exited);
        assert_ne!(first, second);
        assert!(running(second));
        sessions.shutdown().await.unwrap();
        gone(second).await;
    }

    fn cache_key(uri: &str, args: &[std::ffi::OsString]) -> catalog_cache::Key {
        let command = args
            .iter()
            .position(|arg| arg == "--")
            .map_or(&[][..], |at| &args[at + 1..]);
        catalog_cache::key(uri, command, std::env::current_dir().ok().as_deref())
    }

    fn cache_file(dir: &std::path::Path, key: &catalog_cache::Key) -> Vec<u8> {
        std::fs::read(dir.join(format!("{key}.json"))).unwrap()
    }

    // Copies the recording stored under one key to another, so a server whose argv differs
    // starts from a catalog it does not serve. Returns the bytes now cached.
    fn seed(dir: &std::path::Path, from: &catalog_cache::Key, to: &catalog_cache::Key) -> Vec<u8> {
        let entry = catalog_cache::load(dir, from).expect("the first mount stored a catalog");
        catalog_cache::store(dir, to, entry.credential, &entry.recording).unwrap();
        cache_file(dir, to)
    }

    // The running session of the only server. No lease is held: a held lease would keep the
    // revalidation waiting behind it.
    fn live(vfs: &Vfs) -> Arc<session::Live> {
        vfs.supervisors[0].link().expect("the server is running")
    }

    // The fixture creates a marker file when it receives the request it was told to hold; it
    // has no other signal to give.
    async fn appeared(marker: &std::path::Path) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !marker.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the fixture never received the held request");
    }

    // Waits for the background revalidation that the first start began.
    async fn revalidated(vfs: &Vfs) {
        tokio::time::timeout(Duration::from_secs(30), live(vfs).revalidated())
            .await
            .expect("the cached catalog was never revalidated");
    }

    #[tokio::test]
    async fn the_first_start_revalidates_the_cached_catalog_and_reports_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, log) = (dir.path().join("fail"), dir.path().join("log"));
        let extra = format!(" --request-log {}", log.display());
        let recorded = cached_fixture_args(dir.path(), &marker, &extra);
        populate(&recorded, &log).await;
        let serving = cached_fixture_args(dir.path(), &marker, &format!("{extra} --tools-only"));
        let (from, to) = (
            cache_key("stdio://", &recorded),
            cache_key("stdio://", &serving),
        );
        let stale = seed(dir.path(), &from, &to);

        let (vfs, sessions) = mount(&serving).await;
        assert_eq!(status_fields(&vfs).await[1], "cold");
        assert_ne!(call_do_stuff(&vfs).await.status, ToolStatus::Error);
        revalidated(&vfs).await;
        let status = status_fields(&vfs).await;
        assert_eq!(
            (status[1].as_str(), status[3].as_str()),
            ("ready", "catalog changed: remount to apply")
        );
        assert_ne!(cache_file(dir.path(), &to), stale);
        sessions.shutdown().await.unwrap();

        // The next mount shows what the server serves now, so nothing is left to apply.
        let (vfs, sessions) = mount(&serving).await;
        assert_ne!(call_do_stuff(&vfs).await.status, ToolStatus::Error);
        revalidated(&vfs).await;
        assert_eq!(status_fields(&vfs).await[3], "");
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_unchanged_catalog_is_fetched_again_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, log) = (dir.path().join("fail"), dir.path().join("log"));
        let extra = format!(" --request-log {}", log.display());
        let args = cached_fixture_args(dir.path(), &marker, &extra);
        populate(&args, &log).await;
        let key = cache_key("stdio://", &args);
        let cached = cache_file(dir.path(), &key);

        let (vfs, sessions) = mount(&args).await;
        assert_ne!(call_do_stuff(&vfs).await.status, ToolStatus::Error);
        revalidated(&vfs).await;
        assert_eq!(status_fields(&vfs).await[3], "");
        assert!(logged(&log).contains(&"tools/list".to_owned()));
        assert_eq!(cache_file(dir.path(), &key), cached);
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_revalidation_keeps_the_cached_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, log) = (dir.path().join("fail"), dir.path().join("log"));
        let extra = format!(" --request-log {}", log.display());
        let recorded = cached_fixture_args(dir.path(), &marker, &extra);
        populate(&recorded, &log).await;
        let failing =
            cached_fixture_args(dir.path(), &marker, &format!("{extra} --fail-tools-page-2"));
        let to = cache_key("stdio://", &failing);
        let cached = seed(dir.path(), &cache_key("stdio://", &recorded), &to);

        let (vfs, sessions) = mount(&failing).await;
        assert_ne!(call_do_stuff(&vfs).await.status, ToolStatus::Error);
        revalidated(&vfs).await;
        let status = status_fields(&vfs).await;
        assert_eq!(status[1], "ready");
        assert!(
            status[3].starts_with("catalog revalidation failed: ")
                && status[3].contains("tools page 2"),
            "{status:?}"
        );
        assert_eq!(cache_file(dir.path(), &to), cached);
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_ends_a_revalidation_that_is_still_waiting_for_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, log) = (dir.path().join("fail"), dir.path().join("log"));
        let (held, exited) = (dir.path().join("held"), dir.path().join("exited"));
        let extra = format!(" --request-log {}", log.display());
        let recorded = cached_fixture_args(dir.path(), &marker, &extra);
        populate(&recorded, &log).await;
        let holding = cached_fixture_args(
            dir.path(),
            &marker,
            &format!(
                "{extra} --hold-discovery {} --exit-marker {}",
                held.display(),
                exited.display()
            ),
        );
        seed(
            dir.path(),
            &cache_key("stdio://", &recorded),
            &cache_key("stdio://", &holding),
        );

        let (vfs, sessions) = mount(&holding).await;
        assert_ne!(call_do_stuff(&vfs).await.status, ToolStatus::Error);
        let live = live(&vfs);
        tokio::time::timeout(Duration::from_secs(30), live.fetching())
            .await
            .expect("the revalidation never began");
        // The server has the discovery request in hand and will not answer it.
        appeared(&held).await;
        let status = status_fields(&vfs).await;
        assert_eq!(
            (status[1].as_str(), status[3].as_str()),
            ("ready", "revalidating catalog")
        );
        // Taking and dropping a lease gives a handle on the supervisor's lease count.
        let mut activity = vfs.supervisors[0].lease().await.unwrap().activity();

        tokio::time::timeout(Duration::from_secs(30), sessions.shutdown())
            .await
            .expect("shutdown waited for a revalidation the server never answers")
            .unwrap();
        assert!(exited.exists());
        // The task ended with the session: its lease is gone and it published nothing, not
        // even the failure that a closed transport would have given it.
        tokio::time::timeout(Duration::from_secs(30), activity.wait_for(|a| a.held == 0))
            .await
            .expect("the revalidation outlived the session")
            .unwrap();
        assert_eq!(live.note().as_deref(), Some("revalidating catalog"));
        let status = status_fields(&vfs).await;
        assert_eq!((status[1].as_str(), status[3].as_str()), ("cold", ""));
    }

    // A server that answers one request at a time and stops reading after its first
    // discovery reply: a discovery sent ahead of the first call would leave the call unanswered.
    #[tokio::test]
    async fn the_first_call_runs_before_the_revalidation_on_a_one_request_at_a_time_server() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, log) = (dir.path().join("fail"), dir.path().join("log"));
        let extra = format!(" --request-log {}", log.display());
        let recorded = cached_fixture_args(dir.path(), &marker, &extra);
        populate(&recorded, &log).await;
        let serial = cached_fixture_args(dir.path(), &marker, &format!("{extra} --stop-reading"));
        seed(
            dir.path(),
            &cache_key("stdio://", &recorded),
            &cache_key("stdio://", &serial),
        );

        let (vfs, sessions) = mount(&serial).await;
        let output = call_do_stuff(&vfs).await;
        assert_ne!(
            output.status,
            ToolStatus::Error,
            "{}",
            error_message(&output)
        );
        let methods = logged(&log);
        let call = methods.iter().position(|method| method == "tools/call");
        let list = methods.iter().position(|method| method == "tools/list");
        assert!(
            call.is_some() && list.is_none_or(|list| call < Some(list)),
            "{methods:?}"
        );
        tokio::time::timeout(Duration::from_secs(30), live(&vfs).fetching())
            .await
            .expect("the revalidation never began after the call");
        tokio::time::timeout(Duration::from_secs(30), sessions.shutdown())
            .await
            .expect("shutdown waited for a server that stopped reading")
            .unwrap();
    }

    #[tokio::test]
    async fn a_refused_http_server_reads_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, log) = (dir.path().join("fail"), dir.path().join("log"));
        let extra = format!(" --request-log {}", log.display());
        let recorded = cached_fixture_args(dir.path(), &marker, &extra);
        populate(&recorded, &log).await;
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let uri = format!("http://127.0.0.1:{port}/mcp");
        seed(
            dir.path(),
            &cache_key("stdio://", &recorded),
            &cache_key(&uri, &[]),
        );
        let args: Vec<std::ffi::OsString> = [
            OsStr::new("--cache-dir"),
            dir.path().as_os_str(),
            OsStr::new("/mount"),
            OsStr::new("--server"),
            OsStr::new("ox-say"),
            OsStr::new(&uri),
        ]
        .into_iter()
        .map(Into::into)
        .collect();

        let (vfs, sessions) = mount(&args).await;
        let view = vfs.view();
        let server = vfs.lookup(&view, ROOT, OsStr::new("ox-say")).unwrap().ino;
        let tools = vfs.lookup(&view, server, OsStr::new("tools")).unwrap().ino;
        assert!(listing(&view, tools).contains(&"do_stuff".to_owned()));
        let tool = vfs
            .lookup(&view, tools, OsStr::new("do_stuff"))
            .unwrap()
            .ino;
        assert!(!read_all(&vfs, tool).await.is_empty());

        let opened = vfs.open(&view, tool).await.unwrap();
        let output = vfs
            .invoke(&view, tool, opened.fh, Map::new())
            .await
            .unwrap();
        assert_eq!(output.status, ToolStatus::Error);
        let expected = format!(
            "{{\"error\":{{\"message\":\"oxmcp: ox-say is not running: nothing listens at http://127.0.0.1:{port} (connection refused)\"}}}}"
        );
        assert_eq!(String::from_utf8(output.bytes).unwrap(), expected);
        assert_eq!(status_fields(&vfs).await[1], "failed");
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_stops_a_lazily_started_server() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, log) = (dir.path().join("fail"), dir.path().join("log"));
        let exited = dir.path().join("exited");
        let extra = format!(
            " --request-log {} --exit-marker {}",
            log.display(),
            exited.display()
        );
        let args = cached_fixture_args(dir.path(), &marker, &extra);
        populate(&args, &log).await;
        std::fs::remove_file(&exited).unwrap();

        let (vfs, sessions) = mount(&args).await;
        let output = call_do_stuff(&vfs).await;
        assert_ne!(output.status, ToolStatus::Error);
        assert!(!exited.exists());
        sessions.shutdown().await.unwrap();
        assert!(exited.exists());
        let output = call_do_stuff(&vfs).await;
        assert_eq!(output.status, ToolStatus::Error);
        assert_eq!(error_message(&output), "server not running: shutting down");

        std::fs::write(&log, b"").unwrap();
        let (_vfs, sessions) = mount(&args).await;
        sessions.shutdown().await.unwrap();
        assert_eq!(logged(&log), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_different_argv_misses_the_catalog_cache() {
        let cache = tempfile::tempdir().unwrap();
        let marker = cache.path().join("fail");
        let recorded = cached_fixture_args(cache.path(), &marker, "");
        let (_, servers, _, _) = parse_mount(&recorded).unwrap();
        let (_vfs, sessions) = Vfs::connect(servers, MountOptions::posix("oxmcp-tool"), None)
            .await
            .unwrap();
        sessions.shutdown().await.unwrap();
        std::fs::write(&marker, b"").unwrap();
        let other = cached_fixture_args(cache.path(), &marker, " --fixture-name other");
        let (_, servers, _, _) = parse_mount(&other).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, MountOptions::posix("oxmcp-tool"), None)
            .await
            .expect("a failed server must not fail the mount");
        let view = vfs.view();
        assert_eq!(listing(&view, ROOT), [".", "..", "search", "status"]);
        sessions.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    fn write_token(path: &std::path::Path, token: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, token).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    // An HTTP fixture. With `required` it answers 401 unless the request carries a token now
    // in that file. `extra` are more fixture flags.
    #[cfg(unix)]
    async fn http_fixture(
        required: Option<&std::path::Path>,
        extra: &[&OsStr],
    ) -> (tokio::process::Child, String) {
        use tokio::io::{AsyncBufReadExt as _, BufReader};
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let mut command = tokio::process::Command::new("python3");
        command.arg(fixture).arg("--http").args(extra);
        if let Some(required) = required {
            command.arg("--require-token-file").arg(required);
        }
        let mut server = command
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
        let port = lines.next_line().await.unwrap().expect("a port line");
        (server, format!("http://127.0.0.1:{port}/mcp"))
    }

    #[cfg(unix)]
    fn http_cached_args(
        cache: &std::path::Path,
        token: &std::path::Path,
        uri: &str,
    ) -> Vec<std::ffi::OsString> {
        [
            OsStr::new("--cache-dir"),
            cache.as_os_str(),
            OsStr::new("/mount"),
            OsStr::new("--server"),
            OsStr::new("api"),
            OsStr::new(uri),
            OsStr::new("--bearer-token-file"),
            token.as_os_str(),
        ]
        .into_iter()
        .map(Into::into)
        .collect()
    }

    #[cfg(unix)]
    async fn mounted_tools(args: &[std::ffi::OsString]) -> bool {
        let (_, servers, _, _) = parse_mount(args).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, MountOptions::posix("oxmcp-tool"), None)
            .await
            .expect("a failed server must not fail the mount");
        let view = vfs.view();
        let mounted = listing(&view, ROOT).contains(&"tools".to_owned());
        sessions.shutdown().await.unwrap();
        mounted
    }

    #[cfg(unix)]
    fn plain_cached_args(cache: &std::path::Path, uri: &str) -> Vec<std::ffi::OsString> {
        [
            OsStr::new("--cache-dir"),
            cache.as_os_str(),
            OsStr::new("/mount"),
            OsStr::new("--server"),
            OsStr::new("api"),
            OsStr::new(uri),
        ]
        .into_iter()
        .map(Into::into)
        .collect()
    }

    // The first 12 hex digits of the token's SHA-256, as the fixture's `--token-log` writes them.
    #[cfg(unix)]
    fn digest12(token: &str) -> String {
        use sha2::Digest as _;
        format!("{:x}", sha2::Sha256::digest(token.as_bytes()))[..12].to_owned()
    }

    // `method digest` per POST the fixture received.
    #[cfg(unix)]
    fn tokens_seen(log: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[cfg(unix)]
    fn cached_catalogs(cache: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(cache)
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect()
    }

    // The same catalog, cold then warm: the second mount replays it with the server gone, and
    // the stored entry holds a digest of the token and never the token.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_authenticated_catalog_is_replayed_while_its_token_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, required) = (dir.path().join("cache"), dir.path().join("required"));
        let (token, log) = (dir.path().join("token"), dir.path().join("tokens"));
        write_token(&required, "synthetic-one");
        write_token(&token, "synthetic-one");
        let (mut server, uri) = http_fixture(
            Some(&required),
            &[OsStr::new("--token-log"), log.as_os_str()],
        )
        .await;
        let args = http_cached_args(&cache, &token, &uri);
        assert!(mounted_tools(&args).await);
        let seen = tokens_seen(&log);
        let one = digest12("synthetic-one");
        assert!(seen.contains(&format!("tools/list {one}")), "{seen:?}");
        let stored = cached_catalogs(&cache);
        assert_eq!(stored.len(), 1, "{stored:?}");
        let text = std::fs::read_to_string(&stored[0]).unwrap();
        assert!(!text.contains("synthetic-one"), "{text}");
        server.kill().await.unwrap();
        assert!(mounted_tools(&args).await, "the warm mount did not replay");
    }

    // A rotated token is another credential: the entry is not replayed, the server is asked,
    // and the new catalog replaces the old entry. An unreadable token file replays nothing.
    // Mutation: ignore the stored credential in `Connector::replayable` -> the mount with the
    // rotated token replays the old entry with the server down.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_changed_or_unreadable_token_is_not_replayed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (cache, required) = (dir.path().join("cache"), dir.path().join("required"));
        let (token, log) = (dir.path().join("token"), dir.path().join("tokens"));
        write_token(&required, "synthetic-one synthetic-two");
        write_token(&token, "synthetic-one");
        let (mut server, uri) = http_fixture(
            Some(&required),
            &[OsStr::new("--token-log"), log.as_os_str()],
        )
        .await;
        let args = http_cached_args(&cache, &token, &uri);
        assert!(mounted_tools(&args).await);

        write_token(&token, "synthetic-two");
        std::fs::write(&log, b"").unwrap();
        assert!(mounted_tools(&args).await);
        let seen = tokens_seen(&log);
        let two = digest12("synthetic-two");
        assert!(seen.contains(&format!("tools/list {two}")), "{seen:?}");
        assert_eq!(cached_catalogs(&cache).len(), 1);

        server.kill().await.unwrap();
        assert!(mounted_tools(&args).await, "the entry for the new token");
        write_token(&token, "synthetic-one");
        assert!(!mounted_tools(&args).await, "the old token's entry is gone");
        write_token(&token, "synthetic-two");
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!mounted_tools(&args).await, "an insecure token file");
        std::fs::remove_file(&token).unwrap();
        assert!(!mounted_tools(&args).await, "a missing token file");
    }

    // A catalog discovered with one token must not be filed under another: the token file
    // changes between the `initialize` request and `tools/list`, as the fixture's log shows.
    // The second mount is the control: with no change during discovery, the catalog is stored
    // under the token it carried. Mutation: record only the first request's token in
    // `Ledger::record` -> the first mount stores an entry; stop recording in
    // `BoundedHttpClient::dispatch` -> the control stores nothing.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_token_that_rotates_during_discovery_is_not_stored() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, required) = (dir.path().join("cache"), dir.path().join("required"));
        let (token, next) = (dir.path().join("token"), dir.path().join("next"));
        let log = dir.path().join("tokens");
        write_token(&required, "synthetic-one synthetic-two");
        write_token(&token, "synthetic-one");
        write_token(&next, "synthetic-two");
        let (mut server, uri) = http_fixture(
            Some(&required),
            &[
                OsStr::new("--token-log"),
                log.as_os_str(),
                OsStr::new("--swap-after"),
                OsStr::new("initialize"),
                next.as_os_str(),
                token.as_os_str(),
            ],
        )
        .await;
        assert!(mounted_tools(&http_cached_args(&cache, &token, &uri)).await);
        let seen = tokens_seen(&log);
        let (one, two) = (digest12("synthetic-one"), digest12("synthetic-two"));
        assert!(seen.contains(&format!("initialize {one}")), "{seen:?}");
        assert!(seen.contains(&format!("tools/list {two}")), "{seen:?}");
        assert!(cached_catalogs(&cache).is_empty(), "{seen:?}");

        // The file now holds the second token, so staging it again changes nothing.
        write_token(&next, "synthetic-two");
        assert!(mounted_tools(&http_cached_args(&cache, &token, &uri)).await);
        assert_eq!(cached_catalogs(&cache).len(), 1);
        server.kill().await.unwrap();
        assert!(mounted_tools(&http_cached_args(&cache, &token, &uri)).await);
        write_token(&token, "synthetic-one");
        assert!(
            !mounted_tools(&http_cached_args(&cache, &token, &uri)).await,
            "the entry must be bound to the token it was fetched with"
        );
    }

    // The refusal is a 401 or 403 with a JSON-RPC error body and no challenge header. The entry
    // for the old token goes, and nothing new is stored.
    // Mutation: stop recording the status in `BoundedHttpClient::dispatch` -> the old entry stays.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_request_drops_the_entry_whatever_the_body_says() {
        for status in ["401", "403"] {
            let dir = tempfile::tempdir().unwrap();
            let (cache, required) = (dir.path().join("cache"), dir.path().join("required"));
            let (token, marker) = (dir.path().join("token"), dir.path().join("refuse"));
            write_token(&required, "synthetic-one synthetic-two");
            write_token(&token, "synthetic-one");
            let (_server, uri) = http_fixture(
                Some(&required),
                &[
                    OsStr::new("--refuse"),
                    OsStr::new("notifications/initialized"),
                    OsStr::new(status),
                    marker.as_os_str(),
                ],
            )
            .await;
            let args = http_cached_args(&cache, &token, &uri);
            assert!(mounted_tools(&args).await);
            assert_eq!(cached_catalogs(&cache).len(), 1, "{status}");

            std::fs::write(&marker, b"").unwrap();
            write_token(&token, "synthetic-two");
            mounted_tools(&args).await;
            assert_eq!(cached_catalogs(&cache), Vec::<PathBuf>::new(), "{status}");
        }
    }

    // The token is unchanged, so the warm mount replays without asking the server. The first
    // call is the first request, and it is where a refusal shows. The server stops accepting the
    // token with a JSON-RPC error body and no challenge header, and the entry must go, or every
    // later mount would list a catalog the token may no longer see.
    // Mutation: call `open(None)` instead of `reopen` in `supervise` -> the entry stays.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_revoked_token_drops_the_entry_on_the_first_call_after_a_replay() {
        for status in ["401", "403"] {
            let dir = tempfile::tempdir().unwrap();
            let (cache, required) = (dir.path().join("cache"), dir.path().join("required"));
            let (token, marker) = (dir.path().join("token"), dir.path().join("refuse"));
            write_token(&required, "synthetic-one");
            write_token(&token, "synthetic-one");
            let (mut server, uri) = http_fixture(
                Some(&required),
                &[
                    OsStr::new("--refuse"),
                    OsStr::new("initialize"),
                    OsStr::new(status),
                    marker.as_os_str(),
                ],
            )
            .await;
            let args = http_cached_args(&cache, &token, &uri);
            assert!(mounted_tools(&args).await);
            assert_eq!(cached_catalogs(&cache).len(), 1, "{status}");

            std::fs::write(&marker, b"").unwrap();
            let (vfs, sessions) = mount(&args).await;
            assert!(listing(&vfs.view(), ROOT).contains(&"tools".to_owned()));
            assert_eq!(cached_catalogs(&cache).len(), 1, "{status}");
            let output = call_do_stuff(&vfs).await;
            assert_eq!(output.status, ToolStatus::Error, "{status}");
            assert_eq!(cached_catalogs(&cache), Vec::<PathBuf>::new(), "{status}");
            sessions.shutdown().await.unwrap();
            server.kill().await.unwrap();
            assert!(!mounted_tools(&args).await, "{status}");
        }
    }

    // The helper's token is refused on the first call after a replay, and the helper cannot
    // run again to refresh it, so the call fails on the helper and not on the 401. The entry
    // must still go. The helper succeeds for the digest at mount and the session's first token.
    // Mutation: record a reply only after the retry in `BoundedHttpClient::send` -> the entry stays.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refusal_drops_the_entry_when_the_helper_cannot_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, required) = (dir.path().join("cache"), dir.path().join("required"));
        let marker = dir.path().join("refuse");
        write_token(&required, "synthetic-one");
        let helper = crate::helper_process::python_helper(
            dir.path(),
            "import sys\nfrom pathlib import Path\nleft = Path(__file__).with_name('runs-left')\nruns = int(left.read_text()) if left.exists() else 1000\nif runs == 0:\n    sys.exit(1)\nleft.write_text(str(runs - 1))\nprint('synthetic-one')\n",
        );
        let (mut server, uri) = http_fixture(
            Some(&required),
            &[
                OsStr::new("--refuse"),
                OsStr::new("initialize"),
                OsStr::new("401"),
                marker.as_os_str(),
            ],
        )
        .await;
        let args: Vec<std::ffi::OsString> = [
            OsStr::new("--cache-dir"),
            cache.as_os_str(),
            OsStr::new("/mount"),
            OsStr::new("--server"),
            OsStr::new("api"),
            OsStr::new(uri.as_str()),
            OsStr::new("--bearer-token-command"),
            helper.as_os_str(),
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        assert!(mounted_tools(&args).await);
        assert_eq!(cached_catalogs(&cache).len(), 1);

        std::fs::write(&marker, b"").unwrap();
        std::fs::write(dir.path().join("runs-left"), "2").unwrap();
        let (vfs, sessions) = mount(&args).await;
        assert!(listing(&vfs.view(), ROOT).contains(&"tools".to_owned()));
        assert_eq!(cached_catalogs(&cache).len(), 1);
        let output = call_do_stuff(&vfs).await;
        assert_eq!(output.status, ToolStatus::Error);
        assert_eq!(cached_catalogs(&cache), Vec::<PathBuf>::new());
        sessions.shutdown().await.unwrap();
        server.kill().await.unwrap();
    }

    // A cached server whose entry for token one is older than what it serves now: the entry a
    // server with every capability recorded is copied to the key of a second server that serves
    // tools only, which is the one returned, with its mount arguments, its key and the stale
    // bytes. `extra` are fixture flags for the second server. Both accept tokens one and two.
    #[cfg(unix)]
    async fn stale_authenticated_server(
        dir: &std::path::Path,
        extra: &[&OsStr],
    ) -> (
        tokio::process::Child,
        Vec<std::ffi::OsString>,
        catalog_cache::Key,
        Vec<u8>,
    ) {
        let (cache, required) = (dir.join("cache"), dir.join("required"));
        let token = dir.join("token");
        write_token(&required, "synthetic-one synthetic-two");
        write_token(&token, "synthetic-one");
        let (mut recorded, recorded_uri) = http_fixture(Some(&required), &[]).await;
        let recorded_args = http_cached_args(&cache, &token, &recorded_uri);
        assert!(mounted_tools(&recorded_args).await);
        recorded.kill().await.unwrap();

        let mut flags = vec![OsStr::new("--tools-only")];
        flags.extend_from_slice(extra);
        let (serving, uri) = http_fixture(Some(&required), &flags).await;
        let args = http_cached_args(&cache, &token, &uri);
        let key = cache_key(&uri, &args);
        let stale = seed(&cache, &cache_key(&recorded_uri, &recorded_args), &key);
        (serving, args, key, stale)
    }

    // The first call after a replay starts the server, and its revalidation fetches the catalog
    // again. The file it writes is bound to the token those requests carried, so the next mount
    // replays it with the server gone, and only for that token.
    // Mutation: store `None` as the credential in `Revalidation::run` -> the mount after the
    // shutdown does not replay.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_revalidated_catalog_stays_bound_to_the_token_it_carried() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("tokens");
        let (mut server, args, key, stale) =
            stale_authenticated_server(dir.path(), &[OsStr::new("--token-log"), log.as_os_str()])
                .await;

        let (vfs, sessions) = mount(&args).await;
        assert_ne!(call_do_stuff(&vfs).await.status, ToolStatus::Error);
        revalidated(&vfs).await;
        assert_eq!(
            status_fields(&vfs).await[3],
            "catalog changed: remount to apply"
        );
        let seen = tokens_seen(&log);
        let one = digest12("synthetic-one");
        assert!(seen.contains(&format!("tools/list {one}")), "{seen:?}");
        let fresh = cache_file(&dir.path().join("cache"), &key);
        assert_ne!(fresh, stale);
        assert!(!String::from_utf8_lossy(&fresh).contains("synthetic-one"));
        sessions.shutdown().await.unwrap();

        server.kill().await.unwrap();
        assert!(
            mounted_tools(&args).await,
            "the revalidated entry did not replay"
        );
        write_token(&dir.path().join("token"), "synthetic-two");
        assert!(!mounted_tools(&args).await, "another token's replay");
    }

    // The revalidation's `tools/list` is answered with 401 or 403, a JSON-RPC error body and no
    // challenge header: the entry the mount replayed goes, though the call itself went through.
    // Mutation: look at the ledger only after `fetched?` in `Revalidation::run` -> the entry stays.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refusal_during_revalidation_drops_the_entry() {
        for status in ["401", "403"] {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("refuse");
            let (_server, args, key, _) = stale_authenticated_server(
                dir.path(),
                &[
                    OsStr::new("--refuse"),
                    OsStr::new("tools/list"),
                    OsStr::new(status),
                    marker.as_os_str(),
                ],
            )
            .await;
            let entry = dir.path().join("cache").join(format!("{key}.json"));
            std::fs::write(&marker, b"").unwrap();

            let (vfs, sessions) = mount(&args).await;
            assert!(entry.exists(), "{status}");
            assert_ne!(call_do_stuff(&vfs).await.status, ToolStatus::Error);
            revalidated(&vfs).await;
            let detail = status_fields(&vfs).await.remove(3);
            assert!(
                detail.starts_with("catalog revalidation failed: "),
                "{detail}"
            );
            assert!(!entry.exists(), "{status}");
            sessions.shutdown().await.unwrap();
        }
    }

    // The token file changes after the first call, so the revalidation's requests do not all
    // carry the token the session began with. The changed catalog it fetched is not filed.
    // Mutation: ignore the ledger in `Revalidation::run` -> the file is replaced.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_token_that_rotates_before_the_revalidation_stores_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (token, next, log) = (
            dir.path().join("token"),
            dir.path().join("next"),
            dir.path().join("tokens"),
        );
        write_token(&next, "synthetic-two");
        let (_server, args, key, stale) = stale_authenticated_server(
            dir.path(),
            &[
                OsStr::new("--token-log"),
                log.as_os_str(),
                OsStr::new("--swap-after"),
                OsStr::new("tools/call"),
                next.as_os_str(),
                token.as_os_str(),
            ],
        )
        .await;

        let (vfs, sessions) = mount(&args).await;
        assert_ne!(call_do_stuff(&vfs).await.status, ToolStatus::Error);
        revalidated(&vfs).await;
        let seen = tokens_seen(&log);
        let two = digest12("synthetic-two");
        assert!(seen.contains(&format!("tools/list {two}")), "{seen:?}");
        assert_eq!(cache_file(&dir.path().join("cache"), &key), stale);
        sessions.shutdown().await.unwrap();
    }

    // The cache key ignores credentials, so a catalog recorded for no credential is on disk
    // under the key a credential mount of the same endpoint would load, and the reverse.
    // Mutation: compare only `entry.credential.is_some()` in `Connector::replayable` -> the
    // credential mount below lists tools.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_plain_and_an_authenticated_mount_never_replay_each_others_catalogs() {
        let dir = tempfile::tempdir().unwrap();
        let (token, required) = (dir.path().join("token"), dir.path().join("required"));
        write_token(&token, "synthetic-one");
        write_token(&required, "synthetic-one");

        let cache = dir.path().join("plain-first");
        let (mut server, uri) = http_fixture(None, &[]).await;
        let plain = plain_cached_args(&cache, &uri);
        assert!(mounted_tools(&plain).await);
        assert_eq!(cached_catalogs(&cache).len(), 1);
        server.kill().await.unwrap();
        assert!(mounted_tools(&plain).await);
        assert!(!mounted_tools(&http_cached_args(&cache, &token, &uri)).await);

        let cache = dir.path().join("credential-first");
        let (mut server, uri) = http_fixture(Some(&required), &[]).await;
        let authenticated = http_cached_args(&cache, &token, &uri);
        assert!(mounted_tools(&authenticated).await);
        server.kill().await.unwrap();
        assert!(mounted_tools(&authenticated).await);
        assert!(!mounted_tools(&plain_cached_args(&cache, &uri)).await);
    }

    // A key file that others could read cannot bind anything: the server mounts, uncached.
    // Mutation: drop the mode check in `read_key` -> an entry is stored.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_insecure_credential_key_leaves_an_authenticated_server_uncached() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (cache, required) = (dir.path().join("cache"), dir.path().join("required"));
        let token = dir.path().join("token");
        write_token(&required, "synthetic-one");
        write_token(&token, "synthetic-one");
        std::fs::create_dir(&cache).unwrap();
        let key = cache.join("credential.key");
        std::fs::write(&key, [7u8; 32]).unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (mut server, uri) = http_fixture(Some(&required), &[]).await;
        let args = http_cached_args(&cache, &token, &uri);
        assert!(mounted_tools(&args).await);
        assert_eq!(cached_catalogs(&cache), Vec::<PathBuf>::new());
        server.kill().await.unwrap();
        assert!(!mounted_tools(&args).await);
    }

    // A token command is run at mount to learn the current token, and again when the server
    // starts.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_token_command_catalog_is_replayed_until_its_token_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, required) = (dir.path().join("cache"), dir.path().join("required"));
        write_token(&required, "synthetic-one synthetic-two");
        let helper = crate::helper_process::python_helper(
            dir.path(),
            "from pathlib import Path\nprint(Path(__file__).with_name('helper-token').read_text().strip())\n",
        );
        let source = dir.path().join("helper-token");
        std::fs::write(&source, "synthetic-one").unwrap();
        let (mut server, uri) = http_fixture(Some(&required), &[]).await;
        let args: Vec<std::ffi::OsString> = [
            OsStr::new("--cache-dir"),
            cache.as_os_str(),
            OsStr::new("/mount"),
            OsStr::new("--server"),
            OsStr::new("api"),
            OsStr::new(uri.as_str()),
            OsStr::new("--bearer-token-command"),
            helper.as_os_str(),
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        assert!(mounted_tools(&args).await);
        assert_eq!(cached_catalogs(&cache).len(), 1);
        server.kill().await.unwrap();
        assert!(mounted_tools(&args).await, "the warm mount did not replay");
        std::fs::write(&source, "synthetic-two").unwrap();
        assert!(!mounted_tools(&args).await);
    }

    #[tokio::test]
    async fn a_deny_pattern_that_matches_nothing_is_reported() {
        let captured = Captured::start();
        let args = fixture_args(&["--deny-tool", "no_such_tool", "--deny-tool", "lookup"]);
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let (_vfs, sessions) = Vfs::connect(servers, MountOptions::posix("oxmcp-tool"), None)
            .await
            .unwrap();
        let lines = captured.lines();
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains("no_such_tool"))
                .count(),
            1,
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("lookup")),
            "{lines:?}"
        );
        sessions.shutdown().await.unwrap();
    }
}
