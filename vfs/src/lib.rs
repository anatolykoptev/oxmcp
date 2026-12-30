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

/// Negotiate the protocol for the stateless HTTP and stdio adapters.
pub fn mcp_version(requested: &serde_json::Value) -> Option<&'static str> {
    const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
    let version = requested.as_str()?;
    Some(
        VERSIONS
            .into_iter()
            .find(|v| *v == version)
            .unwrap_or(VERSIONS[0]),
    )
}

mod policy;
mod recovery;
mod search;
mod session;
#[cfg(target_os = "macos")]
pub use session::local::{LocalServer, local_token};
mod share;
mod stdio;
mod supervisor;
#[cfg(unix)]
mod token;
mod tool;
mod tool_filter;
mod tree;

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::io::{self, Write};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use crate::cache::{Cache, FetchTime};
use crate::recovery::Access;
use crate::tree::{Kind, MIME, Node};

pub use live::View;
pub use mcp::{is_sha256_hex, matches_response_id};
pub use search::{run as search_script, run_index as search_index};
pub use session::{
    BearerRefusal, SERVER_FLAG, Server, Sessions, apply_default_cache_dir, bearer_refusal,
    has_url_credentials, parse_mount, parse_mountpoint, take_token_env,
};
pub use share::{Caller, ShareUsers, user_name};
pub use stdio::SHUTDOWN_GRACE;
pub use tool::{Descriptor, SearchRow, ToolArgs, input as tool_input, parse_tool_args};

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use tool::{ScriptTool, parse_script};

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
--progressive-start (macOS, before the mount arguments) exposes named server directories and
status on private multi-server mounts even with an empty cache. Use SERVER/tools/TOOL as soon
as it appears. Merged names and search wait for each server to finish discovery or fail.
--lazy-start (Linux FUSE and macOS NFS, before the mount arguments) delays discovery until
you read a server directory or request its tools, resources or skills. Merged paths and
search request all missing catalogs. Use a private mount without --progressive-start or
--release-after-discovery.
--release-after-discovery (before the mount arguments) stops each stdio server right after its
first discovery has stored the catalog, so a cold mount does not keep every server in memory, and
runs at most 8 such discoveries at a time. The server starts again on its first tool call or
resource read and checks its catalog then. It applies only to a server that has a catalog cache,
a nonzero --idle-timeout and no idle block; any other server keeps running as before.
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

/// How the adapter will use generated POSIX tools.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScriptMode {
    /// Use Bash and the original helper invocation protocol.
    Bash,
    /// Use the helper directly when the interpreter path permits it.
    #[cfg(target_os = "macos")]
    Native,
    /// Keep metadata for a logical, read-only group without executing its scripts.
    #[cfg(target_os = "macos")]
    Shared,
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

/// Private capability probe shared by the macOS adapter and its adjacent helper.
#[cfg(target_os = "macos")]
pub const SCRIPT_PROBE: &str = "--supports-script";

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
    /// Retry a server that failed at mount in the background and add its catalog to the
    /// mounted tree. Set it only for an adapter that takes a fresh [`Vfs::view`] for every
    /// request and can show a catalog that appears later. It has no effect with Windows names.
    pub retry_failed: bool,
}

impl MountOptions {
    /// Linux scripts invoke the helper at this path, as seen by the client.
    pub fn posix(helper: impl Into<PathBuf>) -> Self {
        Self {
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            naming: NamingPolicy::Posix,
            tools: ToolForm::bash(helper),
            retry_failed: false,
        }
    }

    /// Every tool and search inode serves the same executable image.
    pub fn windows(image: Arc<[u8]>) -> Self {
        Self {
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            naming: NamingPolicy::Windows,
            tools: ToolForm::Executable(image),
            retry_failed: false,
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
    // Whoever holds these bytes holds what they cost: a search script carries its budget charge.
    bytes: Bytes,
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

/// Why a recovered server's catalog was not installed. Both carry the connected session back
/// for the caller to close.
pub(crate) enum Refusal {
    ShuttingDown(Arc<session::Live>),
    Graft(Arc<session::Live>, anyhow::Error),
}

#[derive(Default)]
struct Publication {
    // Some(empty) keeps a failed final merge qualified-only.
    pending: Option<BTreeSet<usize>>,
    closed: bool,
}

// The first outcome of `server`, if the mount waits for it. The last outcome publishes the merged
// namespaces and `search` from every catalog admitted by then. If they cannot be added, the view
// stays qualified-only and so do the recoveries after it.
fn settled(
    first_outcomes: &mut Option<BTreeSet<usize>>,
    server: usize,
    view: &View,
    tools: &ToolForm,
) -> Option<View> {
    let waiting = first_outcomes.as_mut()?;
    if !waiting.remove(&server) || !waiting.is_empty() {
        return None;
    }
    match view.aliased(tools) {
        Ok(merged) => {
            *first_outcomes = None;
            Some(merged)
        }
        Err(error) => {
            report(format_args!("adding the merged namespaces: {error:#}"));
            None
        }
    }
}

/// An MCP namespace with live clients, cached resource reads and open handles. A server that
/// failed at mount gains its catalog when a background retry discovers it.
pub struct Vfs {
    catalog: watch::Sender<Arc<View>>,
    publishing: Mutex<Publication>,
    supervisors: Vec<Arc<supervisor::Supervisor<session::Live>>>,
    // The directory inode of each server, and the retry that a first access to it moves forward.
    roots: Vec<u64>,
    accesses: Vec<Option<Arc<Access>>>,
    lazy: bool,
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
        Self::connect_inner(
            servers,
            options,
            limits,
            std::future::pending(),
            ScriptMode::Bash,
            false,
        )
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
        Self::connect_inner(servers, options, limits, stop, ScriptMode::Bash, false).await
    }

    /// Mount with the helper protocol detected by the macOS adapter. With
    /// [`MountOptions::retry_failed`] a named mount that has a validated cached catalog shows
    /// its qualified paths before the servers without one have been discovered.
    #[cfg(target_os = "macos")]
    pub async fn connect_macos(
        servers: Vec<Server>,
        options: MountOptions,
        limits: OpenLimits,
        stop: impl Future<Output = ()>,
        native: bool,
    ) -> anyhow::Result<Option<(Arc<Self>, Sessions)>> {
        let mode = if native {
            ScriptMode::Native
        } else {
            ScriptMode::Bash
        };
        Self::connect_inner(servers, options, Some(limits), stop, mode, true).await
    }

    /// A shared group verifies the advertised read-only definition before each call.
    #[cfg(target_os = "macos")]
    pub async fn connect_shared(
        servers: Vec<Server>,
        timeout: Duration,
        stop: impl Future<Output = ()>,
    ) -> anyhow::Result<Option<(Arc<Self>, Sessions)>> {
        // This logical catalog supplies metadata only. No scripts are executed.
        let mut options = MountOptions::posix("/oxmcp-tool");
        options.request_timeout = timeout;
        Self::connect_inner(servers, options, None, stop, ScriptMode::Shared, false).await
    }

    async fn connect_inner(
        servers: Vec<Server>,
        options: MountOptions,
        limits: Option<OpenLimits>,
        stop: impl Future<Output = ()>,
        mode: ScriptMode,
        early: bool,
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
        let lazy = Server::any_lazy_start(&servers);
        anyhow::ensure!(
            !lazy
                || (options.retry_failed
                    && options.naming == NamingPolicy::Posix
                    && servers.iter().all(|server| server.lazy_start)),
            "--lazy-start requires a POSIX mount with recovery for every server"
        );
        let tools = options.tools.clone();
        let early = early && options.retry_failed;
        let Some(session::Mounted {
            tree,
            mut sessions,
            names,
            retries,
        }) = session::start_servers(servers, options.naming, options.tools, stop, mode, early)
            .await?
        else {
            return Ok(None);
        };
        let retries = if options.retry_failed {
            retries
        } else {
            retries.into_iter().map(|_| None).collect()
        };
        let first_outcomes: BTreeSet<usize> = retries
            .iter()
            .enumerate()
            .filter(|(server, retry)| {
                names[*server].is_some() && retry.as_ref().is_some_and(session::Retry::is_first)
            })
            .map(|(server, _)| server)
            .collect();
        let mounted = SystemTime::now();
        let view = View::new(tree, mounted);
        let vfs = Arc::new(Self {
            roots: (0..names.len())
                .map(|server| view.server_root(server))
                .collect(),
            accesses: retries
                .iter()
                .map(|retry| retry.as_ref().map(|retry| Arc::clone(&retry.access)))
                .collect(),
            lazy,
            catalog: watch::channel(Arc::new(view)).0,
            publishing: Mutex::new(Publication {
                pending: (!first_outcomes.is_empty()).then_some(first_outcomes),
                closed: false,
            }),
            supervisors: sessions.supervisors.clone(),
            request_timeouts: timeouts,
            names,
            handles: Mutex::default(),
            open_budget,
            policy,
            next: AtomicU64::new(1),
            mounted,
        });
        sessions.retry(&vfs, &tools, retries);
        Ok(Some((vfs, sessions)))
    }

    /// Adds the catalog a failed server has discovered, and hands its connected session to the
    /// supervisor. The two happen together, so a tool never shows without a session to call.
    /// While the mount still waits for a first outcome, only the qualified paths are added.
    pub(crate) fn install(
        &self,
        server: usize,
        source: tree::Tree,
        tools: &ToolForm,
        live: Arc<session::Live>,
    ) -> Result<(), Refusal> {
        // One publisher at a time, so no catalog is built from a view another one replaces.
        let mut publication = self.publishing.lock().unwrap();
        if publication.closed {
            return Err(Refusal::ShuttingDown(live));
        }
        let merged = publication.pending.is_none().then_some(tools);
        let next = match self.view().grafted(server, source, merged) {
            Ok(next) => next,
            Err(error) => return Err(Refusal::Graft(live, error)),
        };
        self.supervisors[server]
            .adopt(Arc::clone(&live))
            .map_err(Refusal::ShuttingDown)?;
        // A rejected discovery must not bind a later retry to its credential.
        live.pin_installed_catalog();
        let next = settled(&mut publication.pending, server, &next, tools).unwrap_or(next);
        self.catalog.send_replace(Arc::new(next));
        Ok(())
    }

    /// The first discovery of a server the mount published as pending has failed: the server no
    /// longer holds back the merged namespaces. Its retries are ordinary recoveries.
    pub(crate) fn resolve_initial(&self, server: usize, tools: &ToolForm) {
        let mut publication = self.publishing.lock().unwrap();
        if publication.closed {
            return;
        }
        if let Some(next) = settled(&mut publication.pending, server, &self.view(), tools) {
            self.catalog.send_replace(Arc::new(next));
        }
    }

    /// The first access to a failed server's directory moves its next retry forward.
    fn touch(&self, ino: u64) {
        for (root, access) in self.roots.iter().zip(&self.accesses) {
            if *root == ino
                && let Some(access) = access
            {
                access.touch();
            }
        }
    }

    /// Whether directory reads on this mount can wait for first discovery.
    pub fn lazy_start(&self) -> bool {
        self.lazy
    }

    fn refresh_tools(&self, root: u64) {
        for (&server, supervisor) in self.roots.iter().zip(&self.supervisors) {
            if (root == ROOT || server == root)
                && let Some(live) = supervisor.link()
            {
                live.refresh_if_due();
            }
        }
    }

    /// Schedule any due tool refresh without waiting. For missing lazy catalogs, return
    /// a waiter shared by readers of the same server. A caller holding a snapshot must
    /// refresh it after the wait, even if another reader just finished discovery.
    pub fn request_catalog(
        &self,
        parent: u64,
        name: Option<&[u8]>,
        snapshot: Option<&View>,
    ) -> Option<impl Future<Output = ()> + use<>> {
        match name {
            Some(b"tools") => self.refresh_tools(parent),
            None if parent != ROOT || self.roots.contains(&ROOT) => {
                let view = self.view();
                if let Ok(dir) = view.node(parent)
                    && let Ok(owner) = view.node(dir.parent)
                    && owner.child("tools") == Some(parent)
                {
                    self.refresh_tools(dir.parent);
                } else {
                    self.refresh_tools(parent);
                }
            }
            _ => {}
        }
        if !self.lazy {
            return None;
        }
        let merged = parent == ROOT && name.is_some();
        if let Some(name) = name
            && !(parent == ROOT && name == b"search")
            && !tree::NAMESPACES
                .iter()
                .any(|namespace| name == namespace.as_bytes())
        {
            return None;
        }
        let mut targets = self
            .roots
            .iter()
            .zip(&self.accesses)
            .filter(|(root, _)| merged || **root == parent)
            .filter_map(|(_, access)| access.as_ref())
            .peekable();
        targets.peek()?;
        let waits: Vec<_> = targets.filter_map(|access| access.request()).collect();
        // Observe publication after checking completion, which closes after the new view is live.
        if waits.is_empty()
            && snapshot.is_none_or(|view| view.number() == self.catalog.borrow().number())
        {
            return None;
        }
        Some(async move {
            for mut completion in waits {
                // Dropping the sender announces success, failure or shutdown alike.
                let _ = completion.changed().await;
            }
        })
    }

    /// A lookup of `tools` that found nothing in the directory `ino` asks that server's retry
    /// for its catalog. Any other directory is ignored.
    #[cfg(target_os = "macos")]
    pub fn request_tools(&self, ino: u64) {
        for (root, access) in self.roots.iter().zip(&self.accesses) {
            if *root == ino
                && let Some(access) = access
            {
                access.request_tools();
            }
        }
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
        self.catalog.borrow().clone()
    }

    #[cfg(test)]
    fn watch_view(&self) -> watch::Receiver<Arc<View>> {
        self.catalog.subscribe()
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
        self.touch(parent);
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
        self.touch(ino);
        let (perm, size, modified) = match &node.entry.kind {
            Kind::Directory => (0o500, 0, view.modified()),
            Kind::Tool(tool) => (0o500, tool.executable.image.len() as u64, self.mounted),
            Kind::Search(executable) => {
                // An NFS client can validate a cached script with GETATTR alone.
                self.refresh_tools(ROOT);
                (0o500, executable.image.len() as u64, view.modified())
            }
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
            Kind::Search(executable) => {
                self.refresh_tools(ROOT);
                (executable.image.clone(), None)
            }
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
                (
                    Bytes::from_owner(data.bytes),
                    Some((data.mime, data.digest, data.fetched)),
                )
            }
        };
        // A search script carries its own catalog charge in its bytes, which this handle now
        // holds. Charge each resource snapshot,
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
        // Search is a snapshot for this open, but the next open can see a new catalog.
        let immutable = matches!(&node.entry.kind, Kind::Tool(_));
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
        executable
            .descriptor
            .as_deref()
            .cloned()
            .ok_or(FsError::NotTool)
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
            let digest = node
                .entry
                .attrs
                .get(tree::TOOL_DEFINITION)
                .ok_or_else(|| "missing pinned tool definition".to_owned())?;
            let expected = std::str::from_utf8(digest).map_err(|error| error.to_string())?;
            if let Some(policy) = &self.policy
                && let Err(reason) = policy
                    .check(
                        node.server,
                        &tool.name,
                        expected,
                        &arguments,
                        caller.as_ref(),
                    )
                    .await
            {
                return Err(format!("denied by policy: {reason}"));
            }
            let (lease, budget) = self.lease(node.server).await?;
            let started = tokio::time::Instant::now();
            let description = node.entry.attrs.get(tree::DESCRIPTION).map(Vec::as_slice);
            tokio::time::timeout(
                budget,
                lease.verify_definition(&tool.name, expected, description),
            )
            .await
            .map_err(|_| "timed out checking tool definition".to_owned())?
            .map_err(|error| error.to_string())?;
            let left = budget
                .checked_sub(started.elapsed())
                .filter(|left| !left.is_zero())
                .ok_or_else(|| "timed out checking tool definition".to_owned())?;
            Ok((lease, left))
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
        let result = lease
            .call_tool(&tool.name, arguments, budget, cancelled, reservation)
            .await;
        Ok(mcp::write_tool_output(result, writer).await)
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

    fn retrying() -> MountOptions {
        let mut options = MountOptions::posix("oxmcp-tool");
        options.retry_failed = true;
        options
    }

    // A stdio fixture that exits 1 the first time it starts and serves the second time.
    pub(super) fn refusing_once(marker: &std::path::Path) -> Vec<std::ffi::OsString> {
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let script =
            "if [ ! -e \"$1\" ]; then : > \"$1\"; exit 1; fi; exec python3 \"$2\" --modern";
        [
            OsStr::new("stdio://"),
            OsStr::new("--command"),
            OsStr::new("sh"),
            OsStr::new("-c"),
            OsStr::new(script),
            OsStr::new("sh"),
            marker.as_os_str(),
            fixture.as_os_str(),
        ]
        .into_iter()
        .map(Into::into)
        .collect()
    }

    // Starts the HTTP fixture and returns it with the port it prints. A fixture that exits,
    // stays silent or prints anything else fails here and says what became of it, instead of
    // showing up later as a retry that never succeeds.
    async fn spawn_http_fixture(args: &[&OsStr]) -> (tokio::process::Child, u16) {
        use tokio::io::{AsyncBufReadExt as _, BufReader};
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let mut server = tokio::process::Command::new("python3")
            .arg(fixture)
            .arg("--http")
            .args(args)
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("python3 starts");
        let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
        let first = tokio::time::timeout(Duration::from_secs(10), lines.next_line()).await;
        let Ok(Ok(Some(line))) = first else {
            let state = match tokio::time::timeout(Duration::from_secs(1), server.wait()).await {
                Ok(Ok(status)) => format!("exited with {status}"),
                Ok(Err(error)) => format!("could not be inspected: {error}"),
                Err(_) => "is still running".to_owned(),
            };
            match first {
                Err(_) => panic!("the HTTP fixture printed no port within 10s and {state}"),
                Ok(Err(error)) => panic!("reading the HTTP fixture's output failed: {error}"),
                Ok(_) => panic!("the HTTP fixture closed its output before a port and {state}"),
            }
        };
        let port = line
            .parse()
            .unwrap_or_else(|_| panic!("the HTTP fixture's first line is not a port: {line:?}"));
        (server, port)
    }

    #[tokio::test]
    #[should_panic(expected = "closed its output before a port and exited with exit status: 1")]
    async fn a_fixture_that_exits_before_its_port_fails_at_once_and_says_so() {
        spawn_http_fixture(&[OsStr::new("--port"), OsStr::new("not-a-port")]).await;
    }

    // The catalog the retry installs, or what the mount shows when it does not within 30s.
    async fn await_view(
        vfs: &Vfs,
        changes: &mut watch::Receiver<Arc<View>>,
        number: u64,
    ) -> Result<Arc<View>, String> {
        let waited = tokio::time::timeout(
            Duration::from_secs(30),
            changes.wait_for(|view| view.number() == number),
        )
        .await;
        let Ok(view) = waited else {
            let view = vfs.view();
            let status = vfs.lookup(&view, ROOT, OsStr::new("status")).unwrap().ino;
            let text = String::from_utf8_lossy(&read_all(vfs, status).await).into_owned();
            return Err(format!(
                "the retry must install catalog {number}; the mount is at {} and its status reads:\n{text}",
                view.number()
            ));
        };
        Ok(view.unwrap().clone())
    }

    async fn next_view(
        vfs: &Vfs,
        changes: &mut watch::Receiver<Arc<View>>,
        number: u64,
    ) -> Arc<View> {
        await_view(vfs, changes, number)
            .await
            .unwrap_or_else(|text| panic!("{text}"))
    }

    // What a plain TCP connect to the fixture's loopback port does, so a timeout in a sandbox
    // that denies the connection itself reads differently from a retry that went wrong.
    async fn loopback_connect(port: u16) -> String {
        let attempt = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
        )
        .await;
        match attempt {
            Ok(Ok(_)) => format!("a connect to 127.0.0.1:{port} succeeds"),
            Ok(Err(error)) => format!(
                "a connect to 127.0.0.1:{port} fails with {:?}: {error}",
                error.kind()
            ),
            Err(_) => format!("a connect to 127.0.0.1:{port} does not finish within 2s"),
        }
    }

    #[tokio::test]
    async fn the_loopback_probe_tells_a_listening_port_from_a_closed_one() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(loopback_connect(port).await.ends_with("succeeds"));
        // The probe dropped its client. Its ephemeral port has no listener.
        // Keep the accepted socket alive so we never race to reclaim a freed listener port.
        let (_peer, client) = listener.accept().await.unwrap();
        let closed = loopback_connect(client.port()).await;
        assert!(closed.contains("ConnectionRefused"), "{closed}");
    }

    async fn call(vfs: &Vfs, view: &View, tool: u64) -> ToolOutput {
        let opened = vfs.open(view, tool).await.unwrap();
        vfs.invoke(view, tool, opened.fh, Map::new()).await.unwrap()
    }

    #[tokio::test]
    async fn a_server_that_refuses_its_first_connection_is_ready_without_a_remount() {
        let cache = tempfile::tempdir().unwrap();
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let offline = cache.path().join("offline");
        std::fs::write(&offline, b"").unwrap();
        let (_http, port) =
            spawn_http_fixture(&[OsStr::new("--offline-while"), offline.as_os_str()]).await;
        let uri = format!("http://127.0.0.1:{port}/mcp");
        let args: Vec<std::ffi::OsString> = [
            OsStr::new("--cache-dir"),
            cache.path().as_os_str(),
            OsStr::new("/mount"),
            OsStr::new("--server"),
            OsStr::new("good"),
            OsStr::new("stdio://"),
            OsStr::new("--command"),
            OsStr::new("python3"),
            fixture.as_os_str(),
            OsStr::new("--modern"),
            OsStr::new("--server"),
            OsStr::new("down"),
            OsStr::new(&uri),
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, retrying(), None)
            .await
            .expect("a failed server must not fail the mount");
        let mut changes = vfs.watch_view();
        let view = vfs.view();
        assert_eq!(view.number(), 0);
        let good = vfs.lookup(&view, ROOT, OsStr::new("good")).unwrap().ino;
        let good_tools = vfs.lookup(&view, good, OsStr::new("tools")).unwrap().ino;
        let good_tool = vfs
            .lookup(&view, good_tools, OsStr::new("do_stuff"))
            .unwrap()
            .ino;
        let status = vfs.lookup(&view, ROOT, OsStr::new("status")).unwrap().ino;
        let before = String::from_utf8(read_all(&vfs, status).await).unwrap();
        let down_row = before
            .lines()
            .find(|line| line.starts_with("down\tfailed\t"))
            .unwrap_or_else(|| panic!("{before}"));
        assert!(down_row.contains("connecting to down: "), "{down_row}");
        assert!(down_row.contains(" (next retry 20"), "{down_row}");
        // The first access to the failed server's directory retries it at once.
        let access = vfs.accesses[1].clone().expect("down failed at mount");
        assert!(vfs.accesses[0].is_none());
        assert!(!access.touched());
        resume_http_fixture(&offline);
        let down = vfs.lookup(&view, ROOT, OsStr::new("down")).unwrap();
        assert!(access.touched());
        let view = match await_view(&vfs, &mut changes, 1).await {
            Ok(view) => view,
            Err(text) => panic!("{text}\n{}", loopback_connect(port).await),
        };
        assert!(vfs.attr(&view, ROOT, None).unwrap().modified > down.modified);
        assert_eq!(
            vfs.lookup(&view, ROOT, OsStr::new("down")).unwrap().ino,
            down.ino
        );
        assert_eq!(
            vfs.lookup(&view, ROOT, OsStr::new("good")).unwrap().ino,
            good
        );
        assert_eq!(
            vfs.lookup(&view, good_tools, OsStr::new("do_stuff"))
                .unwrap()
                .ino,
            good_tool
        );
        assert_eq!(
            vfs.lookup(&view, ROOT, OsStr::new("status")).unwrap().ino,
            status
        );
        let tools = vfs
            .lookup(&view, down.ino, OsStr::new("tools"))
            .unwrap()
            .ino;
        let tool = vfs
            .lookup(&view, tools, OsStr::new("do_stuff"))
            .unwrap()
            .ino;
        assert_ne!(call(&vfs, &view, tool).await.status, ToolStatus::Error);
        // The name the first server already holds stays with it; the newcomer is prefixed.
        let merged = vfs.lookup(&view, ROOT, OsStr::new("tools")).unwrap().ino;
        assert_eq!(
            vfs.lookup(&view, merged, OsStr::new("do_stuff"))
                .unwrap()
                .ino,
            good_tool
        );
        let prefixed = vfs
            .lookup(&view, merged, OsStr::new("down:do_stuff"))
            .unwrap()
            .ino;
        assert_eq!(prefixed, tool);
        let search = vfs.lookup(&view, ROOT, OsStr::new("search")).unwrap().ino;
        let script = String::from_utf8(read_all(&vfs, search).await).unwrap();
        assert!(script.contains("down:do_stuff"), "{script}");
        let after = String::from_utf8(read_all(&vfs, status).await).unwrap();
        let rows: Vec<Vec<&str>> = after.lines().map(|l| l.split('\t').collect()).collect();
        assert_eq!(rows.len(), 2, "{after}");
        for row in &rows {
            assert_eq!((row[1], row[3]), ("ready", ""), "{after}");
        }
        // The retry writes the cache after it installs the catalog, and shutdown waits for it.
        sessions.shutdown().await.unwrap();
        let stored = std::fs::read_dir(cache.path())
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "json")
            })
            .count();
        assert_eq!(stored, 2, "the retried catalog is cached like a first one");
    }

    #[tokio::test]
    async fn a_single_server_that_refuses_its_first_connection_gains_its_tools() {
        let cache = tempfile::tempdir().unwrap();
        let marker = cache.path().join("started");
        let mut args: Vec<std::ffi::OsString> = ["stdio://", "/mount", "--"].map(Into::into).into();
        args.extend(refusing_once(&marker).into_iter().skip(2));
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, retrying(), None)
            .await
            .expect("a failed server must not fail the mount");
        let mut changes = vfs.watch_view();
        let view = vfs.view();
        assert_eq!(listing(&view, ROOT), [".", "..", "search", "status"]);
        // A client reads the first page of the listing before the catalog arrives.
        let first_page = view.readdir(ROOT, 0).unwrap().take(3).last().unwrap();
        assert_eq!((first_page.name, first_page.next_offset), ("search", 3));
        let status = vfs.lookup(&view, ROOT, OsStr::new("status")).unwrap().ino;
        let search = vfs.lookup(&view, ROOT, OsStr::new("search")).unwrap();
        let view = next_view(&vfs, &mut changes, 1).await;
        // It asks for the rest with the offset it was given: nothing it saw repeats or is lost.
        let rest: Vec<_> = view
            .readdir(ROOT, first_page.next_offset)
            .unwrap()
            .map(|entry| (entry.name.to_owned(), entry.next_offset))
            .collect();
        let expected = [("status", 4), ("resources", 5), ("skills", 6), ("tools", 7)];
        assert_eq!(
            rest,
            expected.map(|(name, offset)| (name.to_owned(), offset))
        );
        assert_eq!(
            vfs.lookup(&view, ROOT, OsStr::new("status")).unwrap().ino,
            status
        );
        // A client that cached the old script sees a new modification time.
        let found = vfs.lookup(&view, ROOT, OsStr::new("search")).unwrap();
        assert_eq!(found.ino, search.ino);
        assert!(found.modified > search.modified);
        assert!(found.size > search.size);
        let tools = vfs.lookup(&view, ROOT, OsStr::new("tools")).unwrap().ino;
        let tool = vfs
            .lookup(&view, tools, OsStr::new("do_stuff"))
            .unwrap()
            .ino;
        assert_ne!(call(&vfs, &view, tool).await.status, ToolStatus::Error);
        let ready = status_fields(&vfs).await;
        assert_eq!((ready[0].as_str(), ready[1].as_str()), ("-", "ready"));
        assert_eq!(ready[3], "");
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_recovered_server_that_connects_again_is_checked_against_the_catalog_it_installed() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let mut args: Vec<std::ffi::OsString> = [OsStr::new("--cache-dir"), dir.path().as_os_str()]
            .map(Into::into)
            .into();
        args.extend(["stdio://", "/mount", "--"].map(std::ffi::OsString::from));
        args.extend(refusing_once(&marker).into_iter().skip(2));
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, retrying(), None)
            .await
            .expect("a failed server must not fail the mount");
        let mut changes = vfs.watch_view();
        vfs.attr(&vfs.view(), ROOT, None).unwrap();
        next_view(&vfs, &mut changes, 1).await;

        live(&vfs).stop().await.unwrap();
        assert_ne!(call_do_stuff(&vfs).await.status, ToolStatus::Error);
        revalidated(&vfs).await;
        let status = status_fields(&vfs).await;
        assert_eq!((status[1].as_str(), status[3].as_str()), ("ready", ""));
        sessions.shutdown().await.unwrap();
    }

    // Keep a listening socket throughout. A bound but non-listening port can time out
    // instead of refusing a connection on macOS. The marker records the rejected request.
    fn resume_http_fixture(offline: &std::path::Path) {
        assert_eq!(std::fs::read_to_string(offline).unwrap(), "/mcp");
        std::fs::remove_file(offline).unwrap();
    }

    #[cfg(unix)]
    async fn mount_before_it_is_up(
        args: &[std::ffi::OsString],
        offline: &std::path::Path,
    ) -> (Arc<Vfs>, Sessions) {
        let (_, servers, _, _) = parse_mount(args).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, retrying(), None)
            .await
            .expect("a failed server must not fail the mount");
        resume_http_fixture(offline);
        vfs.lookup(&vfs.view(), ROOT, OsStr::new("api")).unwrap();
        (vfs, sessions)
    }

    // The retry's requests all carry the token file's token, so its catalog is cached for that
    // token and no other, and the retry sends no tool call.
    // Mutation: store the retried catalog under no credential in `rediscover` -> the warm mount
    // does not replay it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_recovered_server_caches_its_catalog_for_the_token_it_carried() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, required) = (dir.path().join("cache"), dir.path().join("required"));
        let (token, log) = (dir.path().join("token"), dir.path().join("tokens"));
        write_token(&required, "synthetic-one synthetic-two");
        write_token(&token, "synthetic-one");
        let offline = dir.path().join("offline");
        std::fs::write(&offline, b"").unwrap();
        let (mut server, port) = spawn_http_fixture(&[
            OsStr::new("--offline-while"),
            offline.as_os_str(),
            OsStr::new("--require-token-file"),
            required.as_os_str(),
            OsStr::new("--token-log"),
            log.as_os_str(),
        ])
        .await;
        let args = http_cached_args(&cache, &token, &format!("http://127.0.0.1:{port}/mcp"));
        let (vfs, sessions) = mount_before_it_is_up(&args, &offline).await;
        let mut changes = vfs.watch_view();
        next_view(&vfs, &mut changes, 1).await;
        sessions.shutdown().await.unwrap();

        let seen = tokens_seen(&log);
        let one = digest12("synthetic-one");
        assert!(seen.contains(&format!("tools/list {one}")), "{seen:?}");
        assert!(seen.iter().all(|line| line.ends_with(&one)), "{seen:?}");
        assert!(!seen.iter().any(|line| line.starts_with("tools/call")));
        let stored = cached_catalogs(&cache);
        assert_eq!(stored.len(), 1, "{stored:?}");
        assert!(
            !std::fs::read_to_string(&stored[0])
                .unwrap()
                .contains("synthetic-one")
        );
        server.kill().await.unwrap();
        assert!(mounted_tools(&args).await, "the warm mount did not replay");
        write_token(&token, "synthetic-two");
        assert!(
            !mounted_tools(&args).await,
            "the entry must be bound to the token it was fetched with"
        );
    }

    // A retry whose requests did not all carry one token stores nothing, though its catalog is
    // installed. The token file changes between `initialize` and `tools/list`.
    // Mutation: pass no ledger to `connect_server` in `rediscover` -> the catalog is stored.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_recovered_server_that_used_two_tokens_caches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, required) = (dir.path().join("cache"), dir.path().join("required"));
        let (token, next) = (dir.path().join("token"), dir.path().join("next"));
        write_token(&required, "synthetic-one synthetic-two");
        write_token(&token, "synthetic-one");
        write_token(&next, "synthetic-two");
        let offline = dir.path().join("offline");
        std::fs::write(&offline, b"").unwrap();
        let (_server, port) = spawn_http_fixture(&[
            OsStr::new("--offline-while"),
            offline.as_os_str(),
            OsStr::new("--require-token-file"),
            required.as_os_str(),
            OsStr::new("--swap-after"),
            OsStr::new("initialize"),
            next.as_os_str(),
            token.as_os_str(),
        ])
        .await;
        let args = http_cached_args(&cache, &token, &format!("http://127.0.0.1:{port}/mcp"));
        let (vfs, sessions) = mount_before_it_is_up(&args, &offline).await;
        let mut changes = vfs.watch_view();
        next_view(&vfs, &mut changes, 1).await;
        sessions.shutdown().await.unwrap();
        assert_eq!(cached_catalogs(&cache), Vec::<PathBuf>::new());
    }

    // A server that refuses the retry's token takes the cached catalog with it, and the retry
    // stores nothing new, whether or not the discovery went on to succeed.
    // Mutation: skip `settle` and `bind` in `rediscover` -> the old entry stays.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_recovery_that_is_refused_drops_the_cached_catalog() {
        for status in ["401", "403"] {
            let dir = tempfile::tempdir().unwrap();
            let (cache, required) = (dir.path().join("cache"), dir.path().join("required"));
            let (token, marker) = (dir.path().join("token"), dir.path().join("refuse"));
            write_token(&required, "synthetic-one synthetic-two");
            write_token(&token, "synthetic-one");
            let offline = dir.path().join("offline");
            let (_server, port) = spawn_http_fixture(&[
                OsStr::new("--offline-while"),
                offline.as_os_str(),
                OsStr::new("--require-token-file"),
                required.as_os_str(),
                OsStr::new("--refuse"),
                OsStr::new("notifications/initialized"),
                OsStr::new(status),
                marker.as_os_str(),
            ])
            .await;
            let args = http_cached_args(&cache, &token, &format!("http://127.0.0.1:{port}/mcp"));
            assert!(mounted_tools(&args).await);
            assert_eq!(cached_catalogs(&cache).len(), 1, "{status}");

            // Keep the same bound socket from seeding through the outage and token refusal.
            std::fs::write(&offline, b"").unwrap();
            std::fs::write(&marker, b"").unwrap();
            write_token(&token, "synthetic-two");
            let (_, servers, _, _) = parse_mount(&args).unwrap();
            let (vfs, sessions) = Vfs::connect(servers, retrying(), None).await.unwrap();
            assert_eq!(
                cached_catalogs(&cache).len(),
                1,
                "outage must not revoke the catalog"
            );
            resume_http_fixture(&offline);
            vfs.lookup(&vfs.view(), ROOT, OsStr::new("api")).unwrap();
            tokio::time::timeout(Duration::from_secs(30), async {
                while !cached_catalogs(&cache).is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{status}: the refused retry left the cached catalog"));
            sessions.shutdown().await.unwrap();
            assert_eq!(cached_catalogs(&cache), Vec::<PathBuf>::new(), "{status}");
        }
    }

    #[tokio::test]
    async fn shutting_down_ends_the_retry_of_a_failed_server() {
        let args: Vec<std::ffi::OsString> =
            ["stdio://", "/mount", "--", "/nonexistent/oxmcp-test-server"]
                .map(Into::into)
                .into();
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, retrying(), None)
            .await
            .expect("a failed server must not fail the mount");
        let changes = vfs.watch_view();
        vfs.attr(&vfs.view(), ROOT, None).unwrap();
        tokio::time::timeout(Duration::from_secs(5), sessions.shutdown())
            .await
            .expect("shutdown waits for no retry")
            .unwrap();
        assert!(!changes.has_changed().unwrap());
        assert_eq!(vfs.view().number(), 0);
    }

    fn named_fixture(name: &str) -> Vec<std::ffi::OsString> {
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        ["--server", name, "stdio://", "--command", "python3"]
            .into_iter()
            .map(Into::into)
            .chain([fixture.into_os_string(), "--modern".into()])
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lazy_start_shares_cold_discovery_and_replays_the_next_mount() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("requests");
        let mut args = idle_args(dir.path(), &format!(" --request-log {}", log.display()));
        args.insert(0, "--lazy-start".into());
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, retrying(), None).await.unwrap();
        assert!(vfs.request_catalog(ROOT, Some(b"status"), None).is_none());
        assert_eq!(status_fields(&vfs).await[1], "cold");
        assert!(!log.exists());
        let tools = vfs.request_catalog(ROOT, Some(b"tools"), None).unwrap();
        let resources = vfs.request_catalog(ROOT, Some(b"resources"), None).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(tools, resources);
        })
        .await
        .expect("both readers get the first catalog");
        assert_eq!(call_do_stuff(&vfs).await.bytes, b"{}");
        assert_eq!(handshakes(&log), 1);
        idle_decision(&vfs).await;
        let row = status_fields(&vfs).await;
        if cfg!(target_os = "macos") && row[1] == "ready" {
            // A framework Python runs inside an application bundle.
            assert!(row[3].starts_with("idle-blocked: ") && row[3].ends_with(".app"));
        } else {
            assert_eq!(row[1], "cold");
        }
        sessions.shutdown().await.unwrap();

        std::fs::remove_file(&log).unwrap();
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, retrying(), None).await.unwrap();
        assert!(vfs.request_catalog(ROOT, Some(b"tools"), None).is_none());
        let view = vfs.view();
        let dir = vfs.lookup(&view, ROOT, OsStr::new("tools")).unwrap().ino;
        assert!(listing(&view, dir).contains(&"do_stuff".to_owned()));
        assert!(!log.exists());
        let (first, second) = tokio::join!(call_do_stuff(&vfs), call_do_stuff(&vfs));
        assert_eq!(first.bytes, b"{}");
        assert_eq!(second.bytes, b"{}");
        assert_eq!(handshakes(&log), 1);
        sessions.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lazy_named_reads_only_start_the_requested_server_until_search() {
        let dir = tempfile::tempdir().unwrap();
        let mut args: Vec<std::ffi::OsString> = vec!["--lazy-start".into(), "/mount".into()];
        for name in ["one", "two"] {
            args.extend(named_fixture(name));
            args.extend(["--request-log".into(), dir.path().join(name).into()]);
        }
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, retrying(), None).await.unwrap();
        assert!(vfs.request_catalog(ROOT, None, None).is_none());
        assert!(vfs.request_catalog(ROOT, Some(b"two"), None).is_none());
        let two = vfs
            .lookup(&vfs.view(), ROOT, OsStr::new("two"))
            .unwrap()
            .ino;
        tokio::time::timeout(
            Duration::from_secs(10),
            vfs.request_catalog(two, None, None).unwrap(),
        )
        .await
        .expect("the second server answers independently");
        assert!(!dir.path().join("one").exists());
        assert_eq!(handshakes(&dir.path().join("two")), 1);
        assert!(listing(&vfs.view(), two).contains(&"tools".to_owned()));
        tokio::time::timeout(
            Duration::from_secs(10),
            vfs.request_catalog(ROOT, Some(b"search"), None).unwrap(),
        )
        .await
        .expect("search resolves all remaining servers");
        assert_eq!(handshakes(&dir.path().join("one")), 1);
        assert_eq!(handshakes(&dir.path().join("two")), 1);
        let view = vfs.view();
        let tools = vfs.lookup(&view, ROOT, OsStr::new("tools")).unwrap().ino;
        let names = listing(&view, tools);
        assert!(names.contains(&"one:do_stuff".to_owned()));
        assert!(names.contains(&"two:do_stuff".to_owned()));
        sessions.shutdown().await.unwrap();
    }

    // Mounts `good` with or without its catalog cache beside `slow`, which has none and whose process
    // writes its PID to `dir/pid`, then waits for the marker `dir/gate` before it serves.
    #[cfg(unix)]
    async fn mount_with_a_gated_server(dir: &std::path::Path, seed: bool) -> (Arc<Vfs>, Sessions) {
        let (cache, gate, pid) = (dir.join("cache"), dir.join("gate"), dir.join("pid"));
        std::fs::create_dir(&cache).unwrap();
        let mut args: Vec<std::ffi::OsString> =
            vec!["--cache-dir".into(), cache.into(), "/mount".into()];
        args.extend(named_fixture("good"));
        args.extend(["--fixture-name", "good"].map(std::ffi::OsString::from));
        if seed {
            let (_, servers, _, _) = parse_mount(&args).unwrap();
            let (_, seeding) = Vfs::connect(servers, retrying(), None).await.unwrap();
            seeding.shutdown().await.unwrap();
        } else {
            args.splice(
                0..0,
                [
                    "--progressive-start",
                    "--release-after-discovery",
                    "--idle-timeout",
                    "600",
                ]
                .map(std::ffi::OsString::from),
            );
        }
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let script = r#"echo $$ > "$3"; until test -f "$1"; do sleep 0.05; done; exec python3 "$2" --modern --fixture-name slow"#;
        args.extend(
            [
                "--server",
                "slow",
                "stdio://",
                "--command",
                "sh",
                "-c",
                script,
                "sh",
            ]
            .map(std::ffi::OsString::from),
        );
        args.extend([
            gate.into_os_string(),
            fixture.into_os_string(),
            pid.into_os_string(),
        ]);
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        tokio::time::timeout(
            Duration::from_secs(20),
            Vfs::connect_inner(
                servers,
                retrying(),
                None,
                std::future::pending(),
                ScriptMode::Bash,
                true,
            ),
        )
        .await
        .expect("the mount must not wait for the server that is still discovering")
        .unwrap()
        .expect("startup has no external stop signal")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_first_cold_catalog_serves_calls_while_another_is_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let (vfs, sessions) = mount_with_a_gated_server(dir.path(), false).await;
        let mut changes = vfs.watch_view();
        let view = tokio::time::timeout(
            Duration::from_secs(15),
            changes.wait_for(|view| view.number() > 0),
        )
        .await
        .expect("the unblocked server must publish")
        .unwrap()
        .clone();
        assert_eq!(listing(&view, ROOT), [".", "..", "good", "slow", "status"]);
        #[cfg(target_os = "linux")]
        tokio::time::timeout(Duration::from_secs(10), async {
            while status_fields(&vfs).await[1] != "cold" {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("an unused discovery must release its session");
        let good = vfs.lookup(&view, ROOT, OsStr::new("good")).unwrap().ino;
        let tools = vfs.lookup(&view, good, OsStr::new("tools")).unwrap().ino;
        let tool = vfs
            .lookup(&view, tools, OsStr::new("do_stuff"))
            .unwrap()
            .ino;
        assert_eq!(
            call(&vfs, &view, tool).await.bytes,
            br#"{"fixture":"good:do_stuff"}"#
        );
        tokio::fs::write(dir.path().join("gate"), b"go")
            .await
            .unwrap();
        let merged = tokio::time::timeout(
            Duration::from_secs(30),
            changes.wait_for(|v| v.number() > view.number()),
        )
        .await
        .expect("the second server must publish")
        .unwrap()
        .clone();
        let all = vfs.lookup(&merged, ROOT, OsStr::new("tools")).unwrap().ino;
        assert_eq!(
            vfs.lookup(&merged, all, OsStr::new("good:do_stuff"))
                .unwrap()
                .ino,
            tool
        );
        assert_eq!(
            vfs.lookup(&merged, all, OsStr::new("do_stuff")).err(),
            Some(FsError::NotFound)
        );
        sessions.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cached_tool_is_callable_before_another_server_finishes_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let (vfs, sessions) = mount_with_a_gated_server(dir.path(), true).await;
        let gate = dir.path().join("gate");
        let mut changes = vfs.watch_view();
        let view = vfs.view();
        // Only the qualified paths: a name that looks unique could still collide with `slow`.
        assert_eq!(listing(&view, ROOT), [".", "..", "good", "slow", "status"]);
        let slow = vfs.lookup(&view, ROOT, OsStr::new("slow")).unwrap().ino;
        assert_eq!(listing(&view, slow), [".", ".."]);
        let status = vfs.lookup(&view, ROOT, OsStr::new("status")).unwrap().ino;
        let text = String::from_utf8(read_all(&vfs, status).await).unwrap();
        let states: Vec<_> = text
            .lines()
            .map(|line| line.split('\t').take(2).collect::<Vec<_>>())
            .collect();
        assert_eq!(states, [["good", "cold"], ["slow", "starting"]]);
        let good = vfs.lookup(&view, ROOT, OsStr::new("good")).unwrap().ino;
        let good_tools = vfs.lookup(&view, good, OsStr::new("tools")).unwrap().ino;
        let good_tool = vfs
            .lookup(&view, good_tools, OsStr::new("do_stuff"))
            .unwrap()
            .ino;
        assert_eq!(
            call(&vfs, &view, good_tool).await.bytes,
            br#"{"fixture":"good:do_stuff"}"#
        );

        tokio::fs::write(&gate, b"go\n").await.unwrap();
        let waited = tokio::time::timeout(
            Duration::from_secs(30),
            changes.wait_for(|view| view.number() > 0),
        )
        .await
        .expect("the gated server must be installed");
        let view = waited.unwrap().clone();
        // What was listed keeps its place; the merged names follow it.
        let names = listing(&view, ROOT);
        assert_eq!(names[..5], [".", "..", "good", "slow", "status"]);
        for namespace in ["tools", "resources", "skills", "search"] {
            assert!(names.iter().any(|name| name == namespace), "{names:?}");
        }
        assert_eq!(
            vfs.lookup(&view, good_tools, OsStr::new("do_stuff"))
                .unwrap()
                .ino,
            good_tool
        );
        // Both servers have `do_stuff`, so neither keeps the short name.
        let merged = vfs.lookup(&view, ROOT, OsStr::new("tools")).unwrap().ino;
        assert_eq!(
            vfs.lookup(&view, merged, OsStr::new("do_stuff")).err(),
            Some(FsError::NotFound)
        );
        assert_eq!(
            vfs.lookup(&view, merged, OsStr::new("good:do_stuff"))
                .unwrap()
                .ino,
            good_tool
        );
        let late = vfs
            .lookup(&view, merged, OsStr::new("slow:do_stuff"))
            .unwrap()
            .ino;
        assert_eq!(
            call(&vfs, &view, late).await.bytes,
            br#"{"fixture":"slow:do_stuff"}"#
        );
        assert_eq!(
            call(&vfs, &view, good_tool).await.bytes,
            br#"{"fixture":"good:do_stuff"}"#
        );
        sessions.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutting_down_stops_a_first_discovery_that_is_still_running() {
        let dir = tempfile::tempdir().unwrap();
        let (vfs, sessions) = mount_with_a_gated_server(dir.path(), true).await;
        let pid = dir.path().join("pid");
        let child = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&pid)
                    && let Ok(child) = text.trim().parse::<libc::pid_t>()
                {
                    break child;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the gated server must start");
        assert!(running(child));
        tokio::time::timeout(Duration::from_secs(10), sessions.shutdown())
            .await
            .expect("shutdown waits for no discovery")
            .unwrap();
        gone(child).await;
        let view = vfs.view();
        assert_eq!(view.number(), 0);
        assert_eq!(listing(&view, ROOT), [".", "..", "good", "slow", "status"]);
        let slow = vfs.lookup(&view, ROOT, OsStr::new("slow")).unwrap().ino;
        assert_eq!(listing(&view, slow), [".", ".."]);
    }

    #[tokio::test]
    async fn a_failed_server_is_not_retried_unless_the_adapter_asks() {
        let args: Vec<std::ffi::OsString> =
            ["stdio://", "/mount", "--", "/nonexistent/oxmcp-test-server"]
                .map(Into::into)
                .into();
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let (vfs, sessions) = Vfs::connect(servers, MountOptions::posix("oxmcp-tool"), None)
            .await
            .expect("a failed server must not fail the mount");
        assert!(vfs.accesses.iter().all(Option::is_none));
        let failed = status_fields(&vfs).await;
        assert!(!failed[3].contains("next retry"), "{failed:?}");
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
    // outer 30 second limit expires. Reject a caller joining the start after the first waiters
    // time out -> the late lease completes immediately with an error.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_request_timeout_covers_the_wait_for_a_start() {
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

        // Join the pending start before opening the gate. The next tool call should not
        // have to fit the interpreter's startup into its own request deadline.
        let mut waiting = Box::pin(vfs.supervisors[0].lease());
        assert!(waiting.as_mut().now_or_never().is_none());
        let mut release = open_gate(&gate);
        let lease = tokio::time::timeout(Duration::from_secs(30), async {
            assert!(release.wait().await.unwrap().success());
            waiting.await.expect("the late caller must join the start")
        })
        .await
        .expect("the start must outlive the timed-out requests");
        let status = status_fields(&vfs).await;
        assert_eq!(status[1], "ready", "{status:?}");
        assert!(!logged(&log).iter().any(|m| m == "tools/call"));

        let output = call_do_stuff(&vfs).await;
        drop(lease);
        assert_ne!(output.status, ToolStatus::Error);
        assert_eq!(output.bytes, b"{}");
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
            // A task reaped after procfs opened the file can disappear during the read.
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return None,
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
        let reaped = std::io::Error::from_raw_os_error(libc::ESRCH);
        assert_eq!(proc_state(Err(reaped), 7), None);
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
        let mut args: Vec<std::ffi::OsString> =
            ["--release-after-discovery", "--idle-timeout", "0"]
                .map(Into::into)
                .into();
        args.extend(cached_fixture_args(
            dir.path(),
            &dir.path().join("fail"),
            &extra,
        ));

        let (vfs, sessions) = mount(&args).await;
        let pid = child_pid(&exited);
        // A zero idle time keeps the server out of its own process group, so it is not released.
        assert_eq!(status_fields(&vfs).await[1], "ready");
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

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_released_server_starts_on_the_first_call_and_revalidates() {
        let dir = tempfile::tempdir().unwrap();
        let exited = dir.path().join("exited");
        let extra = format!(
            " --exit-marker {} --spawn-child /bin/sleep 600",
            exited.display()
        );
        let mut args: Vec<std::ffi::OsString> =
            ["--release-after-discovery", "--idle-timeout", "600"]
                .map(Into::into)
                .into();
        args.extend(cached_fixture_args(
            dir.path(),
            &dir.path().join("fail"),
            &extra,
        ));

        let (vfs, sessions) = mount(&args).await;
        let first = child_pid(&exited);
        assert_eq!(status_fields(&vfs).await[1], "cold");
        assert!(exited.exists());
        gone(first).await;

        let output = call_do_stuff(&vfs).await;
        assert_ne!(output.status, ToolStatus::Error);
        assert_eq!(status_fields(&vfs).await[1], "ready");
        let second = child_pid(&exited);
        assert_ne!(first, second);
        assert!(running(second));
        revalidated(&vfs).await;
        assert_eq!(status_fields(&vfs).await[3], "");
        sessions.shutdown().await.unwrap();
        gone(second).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_unwritable_cache_keeps_the_discovered_session() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("not-a-directory");
        std::fs::write(&cache, b"occupied").unwrap();
        let mut args: Vec<std::ffi::OsString> =
            ["--release-after-discovery", "--idle-timeout", "600"]
                .map(Into::into)
                .into();
        args.extend(cached_fixture_args(&cache, &dir.path().join("fail"), ""));
        let (vfs, sessions) = mount(&args).await;
        assert_eq!(status_fields(&vfs).await[1], "ready");
        sessions.shutdown().await.unwrap();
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
    async fn tool_notifications_publish_names_without_rebinding_existing_commands() {
        for (legacy, warm) in [(true, false), (false, false), (true, true), (false, true)] {
            let dir = tempfile::tempdir().unwrap();
            let changed = dir.path().join("changed");
            let mut args = fixture_args(&["--deny-tool", "blocked"]);
            args.extend([
                "--watch-tools".into(),
                "--tool-change".into(),
                changed.clone().into(),
                "--changed-description".into(),
                changed.clone().into(),
                "--hold-tool".into(),
                dir.path().into(),
            ]);
            if legacy {
                args.push("--legacy".into());
            }
            if warm {
                args.splice(
                    0..0,
                    ["--cache-dir".into(), dir.path().join("cache").into()],
                );
                let (_, seed) = mount(&args).await;
                seed.shutdown().await.unwrap();
            }
            let (vfs, sessions) = mount(&args).await;
            if warm {
                assert_eq!(status_fields(&vfs).await[1], "cold");
            } else if !legacy {
                appeared(&changed.with_extension("subscribed")).await;
            }
            let mut changes = vfs.watch_view();
            let old = vfs.view();
            let tools = vfs.lookup(&old, ROOT, OsStr::new("tools")).unwrap().ino;
            let search = vfs.lookup(&old, ROOT, OsStr::new("search")).unwrap().ino;
            let before = vfs.open(&old, search).await.unwrap();
            assert!(!before.immutable);
            let running = tokio::spawn({
                let vfs = Arc::clone(&vfs);
                async move { call_do_stuff(&vfs).await }
            });
            appeared(&dir.path().join("started")).await;
            let refresh = tokio::time::timeout(
                Duration::from_secs(8),
                next_view(&vfs, &mut changes, old.number() + 1),
            )
            .await;
            if refresh.is_err() {
                std::fs::write(dir.path().join("release"), b"").unwrap();
            }
            let current = refresh.expect("tool notification must not wait for the held call");
            assert!(listing(&old, tools).contains(&"do_stuff".to_owned()));
            let names = listing(&current, tools);
            assert!(names.contains(&"new_tool".to_owned()));
            for name in ["do_stuff", "blocked"] {
                assert!(!names.iter().any(|visible| visible == name));
                assert!(matches!(
                    vfs.lookup(&current, tools, OsStr::new(name)),
                    Err(FsError::NotFound)
                ));
            }
            let snapshot = vfs.read(&current, search, before.fh, 0, u32::MAX).unwrap();
            assert!(String::from_utf8_lossy(snapshot.as_ref()).contains("do_stuff"));
            let index = String::from_utf8(read_all(&vfs, search).await).unwrap();
            assert!(index.contains("new_tool") && !index.contains("do_stuff"));
            std::fs::write(dir.path().join("release"), b"").unwrap();
            assert_eq!(running.await.unwrap().bytes, b"{}");
            let lookup = vfs
                .lookup(&current, tools, OsStr::new("lookup"))
                .unwrap()
                .ino;
            assert!(
                error_message(&call(&vfs, &current, lookup).await)
                    .contains("tool definition changed")
            );
            let new = vfs
                .lookup(&current, tools, OsStr::new("new_tool"))
                .unwrap()
                .ino;
            assert_eq!(call(&vfs, &current, new).await.bytes, b"{}");
            sessions.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_silent_tool_change_reuses_the_callers_listing() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("requests");
        let change = dir.path().join("change");
        let mut args = fixture_args(&["--deny-tool", "blocked"]);
        args.extend([
            "--request-log".into(),
            log.clone().into(),
            "--tool-change".into(),
            change.clone().into(),
        ]);
        let (vfs, sessions) = mount(&args).await;
        let old = vfs.view();
        let tools = vfs.lookup(&old, ROOT, OsStr::new("tools")).unwrap().ino;
        let search = vfs.lookup(&old, ROOT, OsStr::new("search")).unwrap().ino;
        let lookup = vfs.lookup(&old, tools, OsStr::new("lookup")).unwrap().ino;
        let lists = || logged(&log).iter().filter(|m| *m == "tools/list").count();
        let initial = lists();
        std::fs::write(&change, b"").unwrap();
        assert_eq!(call(&vfs, &old, lookup).await.bytes, b"{}");
        let current = vfs.view();
        let names = listing(&current, tools);
        assert!(names.iter().any(|name| name == "new_tool"), "{names:?}");
        assert!(
            !names
                .iter()
                .any(|name| name == "do_stuff" || name == "blocked")
        );
        assert!(listing(&old, tools).iter().any(|name| name == "do_stuff"));
        let index = String::from_utf8(read_all(&vfs, search).await).unwrap();
        assert!(index.contains("new_tool") && !index.contains("do_stuff"));
        assert_eq!(lists() - initial, 2, "one listing with two pages");
        assert_eq!(call(&vfs, &current, lookup).await.bytes, b"{}");
        assert_eq!(vfs.view().number(), current.number());
        assert_eq!(lists() - initial, 4);
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_late_tool_page_cannot_replace_a_newer_unchanged_listing() {
        let dir = tempfile::tempdir().unwrap();
        let change = dir.path().join("change");
        let mut args = fixture_args(&[]);
        args.extend([
            "--tool-change".into(),
            change.clone().into(),
            "--hold-next-page".into(),
            dir.path().into(),
        ]);
        let (vfs, sessions) = mount(&args).await;
        let view = vfs.view();
        let tools = vfs.lookup(&view, ROOT, OsStr::new("tools")).unwrap().ino;
        let lookup = vfs.lookup(&view, tools, OsStr::new("lookup")).unwrap().ino;
        std::fs::write(&change, b"").unwrap();
        assert_eq!(call(&vfs, &view, lookup).await.bytes, b"{}");
        let updated = vfs.view();
        let names = listing(&updated, tools);
        assert!(names.iter().any(|name| name == "new_tool"));

        // Hold the last page of a withdrawal until a newer check confirms the published list.
        std::fs::remove_file(&change).unwrap();
        std::fs::write(dir.path().join("armed"), b"").unwrap();
        let first = tokio::spawn({
            let vfs = Arc::clone(&vfs);
            async move { call(&vfs, &vfs.view(), lookup).await }
        });
        appeared(&dir.path().join("started")).await;
        std::fs::write(&change, b"").unwrap();
        let second = call(&vfs, &updated, lookup).await;
        std::fs::write(dir.path().join("release"), b"").unwrap();
        assert_eq!(second.bytes, b"{}");
        assert_eq!(first.await.unwrap().bytes, b"{}");
        assert_eq!(vfs.view().number(), updated.number());
        assert_eq!(listing(&vfs.view(), tools), names);
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn browsing_a_silent_empty_catalog_finds_the_first_tool() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let empty = dir.path().join("empty");
        std::fs::write(&empty, b"").unwrap();
        let mut args = fixture_args(&[]);
        args.extend([
            "--request-log".into(),
            log.clone().into(),
            "--empty-tools-while".into(),
            empty.clone().into(),
        ]);
        let (vfs, sessions) = mount(&args).await;
        let old = vfs.view();
        let search = vfs.lookup(&old, ROOT, OsStr::new("search")).unwrap().ino;
        assert!(vfs.lookup(&old, ROOT, OsStr::new("tools")).is_err());
        let mut changes = vfs.watch_view();
        let lists = || logged(&log).iter().filter(|m| *m == "tools/list").count();
        assert_eq!(lists(), 1);
        std::fs::remove_file(&empty).unwrap();
        tokio::time::pause();
        tokio::time::advance(cache::TTL).await;
        tokio::time::resume();
        assert!(vfs.request_catalog(ROOT, Some(b"status"), None).is_none());
        assert_eq!(lists(), 1);
        for _ in 0..16 {
            assert!(vfs.request_catalog(ROOT, Some(b"tools"), None).is_none());
        }
        let current = tokio::time::timeout(
            Duration::from_secs(3),
            next_view(&vfs, &mut changes, old.number() + 1),
        )
        .await
        .expect("browsing must discover tools without a call or notification");
        let tools = vfs.lookup(&current, ROOT, OsStr::new("tools")).unwrap().ino;
        assert!(listing(&current, tools).iter().any(|name| name == "lookup"));
        let index = String::from_utf8(read_all(&vfs, search).await).unwrap();
        assert!(index.contains("lookup"));
        assert_eq!(lists(), 3, "one two-page refresh across all readers");

        std::fs::write(&empty, b"").unwrap();
        tokio::time::pause();
        tokio::time::advance(cache::TTL).await;
        tokio::time::resume();
        let old_index = read_all(&vfs, search).await;
        assert_eq!(
            old_index,
            index.as_bytes(),
            "open reads keep their snapshot"
        );
        let cleared = tokio::time::timeout(
            Duration::from_secs(3),
            next_view(&vfs, &mut changes, current.number() + 1),
        )
        .await
        .expect("opening search must also refresh a silent catalog");
        assert_eq!(listing(&cleared, tools), [".", ".."]);
        assert!(
            !String::from_utf8(read_all(&vfs, search).await)
                .unwrap()
                .contains("lookup")
        );
        assert_eq!(lists(), 4, "a complete empty listing removes old names");

        std::fs::remove_file(&empty).unwrap();
        tokio::time::pause();
        tokio::time::advance(cache::TTL).await;
        tokio::time::resume();
        vfs.attr(&cleared, search, None).unwrap();
        let restored = tokio::time::timeout(
            Duration::from_secs(3),
            next_view(&vfs, &mut changes, cleared.number() + 1),
        )
        .await
        .expect("a cached search script may only request attributes");
        assert!(
            listing(&restored, tools)
                .iter()
                .any(|name| name == "lookup")
        );
        assert_eq!(lists(), 6);
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn the_first_cached_call_applies_tool_changes_without_notifications() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("requests");
        let extra = format!(
            " --request-log {} --tool-change {}",
            log.display(),
            dir.path().join("change").display()
        );
        let args = cached_fixture_args(dir.path(), &dir.path().join("fail"), &extra);
        populate(&args, &log).await;
        let (vfs, sessions) = mount(&args).await;
        assert_eq!(status_fields(&vfs).await[1], "cold");
        assert_eq!(call_do_stuff(&vfs).await.bytes, b"{}");
        revalidated(&vfs).await;
        let view = vfs.view();
        let tools = vfs.lookup(&view, ROOT, OsStr::new("tools")).unwrap().ino;
        let names = listing(&view, tools);
        assert!(names.contains(&"new_tool".to_owned()), "{names:?}");
        assert!(!names.contains(&"do_stuff".to_owned()));
        assert_eq!(status_fields(&vfs).await[3], "");
        assert!(!logged(&log).iter().any(|m| m == "subscriptions/listen"));
        sessions.shutdown().await.unwrap();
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

    #[cfg(unix)]
    #[tokio::test]
    async fn an_idle_stop_keeps_the_remount_notice_for_the_mounted_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let extra = format!(" --request-log {}", log.display());
        let recorded = idle_args(dir.path(), &extra);
        let serving = idle_args(dir.path(), &format!("{extra} --tools-only"));
        populate(&recorded, &log).await;
        seed(
            dir.path(),
            &cache_key("stdio://", &recorded),
            &cache_key("stdio://", &serving),
        );
        let (vfs, sessions) = mount(&serving).await;
        assert_ne!(call_do_stuff(&vfs).await.status, ToolStatus::Error);
        idle_decision(&vfs).await;
        let row = status_fields(&vfs).await;
        sessions.shutdown().await.unwrap();
        let expected = "catalog changed: remount to apply";
        if cfg!(target_os = "macos") && row[1] == "ready" {
            // An interpreter inside Python.app keeps its process group alive.
            assert!(row[3].starts_with(&format!("{expected}; idle-blocked: ")));
        } else {
            assert_eq!((row[1].as_str(), row[3].as_str()), ("cold", expected));
        }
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
        assert_eq!(call_do_stuff(&vfs).await.status, ToolStatus::Error);
        assert!(!logged(&log).iter().any(|m| m == "tools/call"));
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
                "{extra} --hold-resources {} --exit-marker {}",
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

    // The server stops at resource discovery. Only the selected tool's verification
    // may precede the first call on a warm connection.
    #[tokio::test]
    async fn the_first_call_runs_before_the_revalidation_on_a_one_request_at_a_time_server() {
        let dir = tempfile::tempdir().unwrap();
        let (marker, log) = (dir.path().join("fail"), dir.path().join("log"));
        let extra = format!(" --request-log {}", log.display());
        let recorded = cached_fixture_args(dir.path(), &marker, &extra);
        populate(&recorded, &log).await;
        let serial = cached_fixture_args(
            dir.path(),
            &marker,
            &format!("{extra} --stop-after-resources"),
        );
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
        let call = call.expect("missing tool invocation");
        let before = &methods[..call];
        assert_eq!(
            before.iter().filter(|m| *m == "tools/list").count(),
            2,
            "{methods:?}"
        );
        assert!(
            !before
                .iter()
                .any(|m| m == "resources/list" || m == "skills/list"),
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

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let mut cold = args;
            cold.splice(0..2, ["--lazy-start".into()]);
            let (_, servers, _, _) = parse_mount(&cold).unwrap();
            let (vfs, sessions) = Vfs::connect(servers, retrying(), None).await.unwrap();
            assert_eq!(status_fields(&vfs).await[1], "cold");
            let server = vfs.lookup(&vfs.view(), ROOT, OsStr::new("ox-say")).unwrap();
            let first = vfs
                .request_catalog(server.ino, Some(b"tools"), None)
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), first)
                .await
                .expect("a failed discovery releases its callers");
            let status = status_fields(&vfs).await;
            assert_eq!(status[1], "failed");
            assert!(status[3].starts_with(&format!(
                "ox-say is not running: nothing listens at http://127.0.0.1:{port} (connection refused)"
            )));
            sessions.shutdown().await.unwrap();
        }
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
        let mut args = extra.to_vec();
        if let Some(required) = required {
            args.extend([OsStr::new("--require-token-file"), required.as_os_str()]);
        }
        let (server, port) = spawn_http_fixture(&args).await;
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

    // The call log acts as the refusal marker, so only the background listing fails.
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
                    OsStr::new("--call-log"),
                    marker.as_os_str(),
                ],
            )
            .await;
            let entry = dir.path().join("cache").join(format!("{key}.json"));
            assert!(!marker.exists());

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

    // Only tool names change. Neither an entirely new credential nor a mixed session may
    // replace names from the original mount, even when both tokens are accepted.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_tool_refresh_stays_with_the_mounted_credential() {
        for when in ["before", "during", "unchanged"] {
            let dir = tempfile::tempdir().unwrap();
            let path = |name: &str| dir.path().join(name);
            let (required, token, change) = (path("required"), path("token"), path("change"));
            write_token(&required, "synthetic-one synthetic-two");
            write_token(&token, "synthetic-one");
            let next = path("next");
            let mut flags = vec![OsStr::new("--tool-change"), change.as_os_str()];
            if when == "during" {
                write_token(&next, "synthetic-two");
                flags.extend([
                    OsStr::new("--swap-after"),
                    OsStr::new("tools/call"),
                    next.as_os_str(),
                    token.as_os_str(),
                ]);
            }
            let (_server, uri) = http_fixture(Some(&required), &flags).await;
            let cache = path("cache");
            let args = http_cached_args(&cache, &token, &uri);
            assert!(mounted_tools(&args).await);
            let key = cache_key(&uri, &args);
            let initial = cache_file(&cache, &key);
            let (vfs, sessions) = mount(&args).await;
            assert_eq!(status_fields(&vfs).await[1], "cold");
            let old = vfs.view();
            let tools = vfs.lookup(&old, ROOT, OsStr::new("tools")).unwrap().ino;
            let lookup = vfs.lookup(&old, tools, OsStr::new("lookup")).unwrap().ino;
            std::fs::write(&change, b"").unwrap();
            if when == "before" {
                write_token(&token, "synthetic-two");
            }
            assert_ne!(call(&vfs, &old, lookup).await.status, ToolStatus::Error);
            revalidated(&vfs).await;
            let names = listing(&vfs.view(), tools);
            let detail = status_fields(&vfs).await.remove(3);
            sessions.shutdown().await.unwrap();
            if when == "unchanged" {
                assert!(names.contains(&"new_tool".to_owned()));
                assert_eq!(detail, "");
            } else {
                assert!(names.contains(&"do_stuff".to_owned()), "{when}: {names:?}");
                assert!(!names.contains(&"new_tool".to_owned()));
                assert_eq!(detail, "catalog changed: remount to apply", "{when}");
                assert_eq!(cache_file(&cache, &key), initial);
            }
        }
    }

    // Signal the same watcher a protocol event wakes. A token can change during the
    // listing itself, and without a cache key there is no proof of identity at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn notified_tools_require_a_verified_mount_identity() {
        for cache_enabled in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let required = dir.path().join("required");
            let token = dir.path().join("token");
            let change = dir.path().join("change");
            write_token(&required, "synthetic-one synthetic-two");
            write_token(&token, "synthetic-one");
            let (_server, uri) = http_fixture(
                Some(&required),
                &[
                    OsStr::new("--watch-tools"),
                    OsStr::new("--tool-change"),
                    change.as_os_str(),
                ],
            )
            .await;
            let mut args = http_cached_args(&dir.path().join("cache"), &token, &uri);
            if !cache_enabled {
                args.drain(..2);
            }
            let (vfs, sessions) = mount(&args).await;
            let old = vfs.view();
            let tools = vfs.lookup(&old, ROOT, OsStr::new("tools")).unwrap().ino;
            std::fs::write(&change, b"").unwrap();
            write_token(&token, "synthetic-two");
            live(&vfs).cache().tools_changed.notify_one();
            tokio::time::timeout(Duration::from_secs(5), live(&vfs).revalidated())
                .await
                .expect("a rejected update leaves a remount notice");
            assert_eq!(listing(&vfs.view(), tools), listing(&old, tools));
            assert_eq!(
                status_fields(&vfs).await[3],
                "catalog changed: remount to apply"
            );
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
        let mut args = vec!["/mount".into()];
        args.extend(named_fixture("docs"));
        let command = args.iter().position(|arg| arg == "--command").unwrap();
        args.splice(
            command..command,
            ["--deny-tool", "no_such_tool", "--deny-tool", "lookup"].map(Into::into),
        );
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let (_vfs, sessions) = Vfs::connect(servers, MountOptions::posix("oxmcp-tool"), None)
            .await
            .unwrap();
        assert_eq!(
            captured.lines(),
            [r#"docs: --deny-tool "no_such_tool" matches no tool"#]
        );
        sessions.shutdown().await.unwrap();
    }

    /// A mount that holds only the catalog `view`, with no server behind it.
    pub(super) fn vfs_over(view: View) -> Vfs {
        Vfs {
            catalog: watch::channel(Arc::new(view)).0,
            publishing: Mutex::default(),
            supervisors: Vec::new(),
            roots: Vec::new(),
            accesses: Vec::new(),
            lazy: false,
            request_timeouts: Vec::new(),
            names: Vec::new(),
            handles: Mutex::default(),
            open_budget: None,
            policy: None,
            next: AtomicU64::new(1),
            mounted: SystemTime::now(),
        }
    }

    // Oracle: the bytes a handle can still read. Mutation: build the script in `Tree::search_executable`
    // as `Executable::script(..)` with the charge left in the tree's ledger, or make `OpenFile::bytes`
    // an `Arc<[u8]>` again -> the pool regains the script while the handle still reads it, and this
    // goes RED.
    #[tokio::test]
    async fn an_open_search_script_stays_charged_until_its_last_reader_is_gone() {
        let tools = ToolForm::bash("oxmcp-tool");
        let paths = tree::Paths::for_mount(1, false).unwrap().pop().unwrap();
        let pool = paths.bytes.clone();
        let mut tree = tree::Tree::build(paths).unwrap();
        tree.add_status().unwrap();
        tree.finish(&tools).unwrap();
        let charged = pool.remaining();
        let vfs = vfs_over(View::new(tree, SystemTime::now()));
        let view = vfs.view();
        let search = vfs.lookup(&view, ROOT, OsStr::new("search")).unwrap().ino;

        let first = vfs.open(&view, search).await.unwrap();
        let second = vfs.open(&view, search).await.unwrap();
        let read = vfs.read(&view, search, first.fh, 0, u32::MAX).unwrap();
        let script = read.as_ref().to_vec();
        drop(read);
        assert!(script.starts_with(b"#!/bin/bash\n"));
        assert_eq!(
            pool.remaining(),
            charged,
            "opening a script charges nothing"
        );

        // The mount moves to a catalog of its own, so no tree or view holds this script now.
        drop(view);
        let other = tree::Tree::empty(
            catalog_budget::CatalogBudget::default(),
            NamingPolicy::Posix,
        )
        .unwrap();
        vfs.catalog
            .send_replace(Arc::new(View::new(other, SystemTime::now())));
        let view = vfs.view();
        assert_eq!(pool.remaining(), charged, "a handle still holds the script");
        let read = vfs.read(&view, search, first.fh, 0, u32::MAX).unwrap();
        assert_eq!(read.as_ref(), script.as_slice());
        drop(read);

        assert!(vfs.release(search, first.fh));
        assert_eq!(
            pool.remaining(),
            charged,
            "another handle still holds the script"
        );
        assert!(vfs.release(search, second.fh));
        assert_eq!(pool.remaining(), charged + script.len());
    }
}
