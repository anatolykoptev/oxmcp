// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
#[cfg(target_os = "macos")]
pub(crate) mod local;

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use futures::future::BoxFuture;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::{AbortHandle, JoinSet};

use crate::catalog_cache;
use crate::recovery::{self, Access, Attempt};
use crate::supervisor::{Lease, Link, Phase, Snapshot, StartFailure, Supervisor};
use crate::tool_filter::ToolFilter;
use crate::{
    DEFAULT_REQUEST_TIMEOUT, MAX_IDLE_TIMEOUT, MAX_REQUEST_TIMEOUT, NamingPolicy, Refusal,
    ShareUsers, ToolForm, Vfs, credential, mcp, policy, report, tree,
};

/// The single-server default token, read from the mounting process's environment.
pub(crate) const TOKEN_ENV: &str = "OXMCP_BEARER_TOKEN";
/// Deprecated spelling of [`TOKEN_ENV`] from the project OxMCP is based on; removed in v0.5.0.
pub(crate) const LEGACY_TOKEN_ENV: &str = "MCPFS_BEARER_TOKEN";
/// Every default-token spelling, none of which a child process may inherit.
pub(crate) const HIDDEN_TOKEN_ENVS: [&str; 2] = [TOKEN_ENV, LEGACY_TOKEN_ENV];

const IDLE_FLAG: &str = "--idle-timeout";
const PROGRESSIVE_FLAG: &str = "--progressive-start";
const LAZY_FLAG: &str = "--lazy-start";
const RELEASE_FLAG: &str = "--release-after-discovery";
/// How many cold discoveries of releasing servers run at once.
const RELEASING_DISCOVERIES: usize = 8;
const TIMEOUT_FLAG: &str = "--request-timeout";
/// Deprecated spelling of [`TIMEOUT_FLAG`] from the fork; same field, removed in v0.5.0.
const TIMEOUT_ALIAS: &str = "--tool-timeout";
const DENY_FLAG: &str = "--deny-tool";
/// Deprecated spelling of [`DENY_FLAG`] from the fork; same list, removed in v0.5.0.
const DENY_ALIAS: &str = "--exclude-tool";
const SHARE_USER_FLAG: &str = "--share-user";
const SHARE_GROUP_FLAG: &str = "--share-group";

/// The raw `--share-user` and `--share-group` values, resolved after parsing.
#[derive(Default)]
struct ShareOptions {
    users: Vec<String>,
    groups: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Spelling {
    Canonical,
    Deprecated,
}

/// Separator between server specifications in a named mount.
pub const SERVER_FLAG: &str = "--server";

/// Recognise both spellings of the request-timeout flag. Every place that treats the flag
/// specially (the three parse sites and their mountpoint look-ahead) goes through here.
fn timeout_flag(arg: &OsStr) -> Option<Spelling> {
    if arg == TIMEOUT_FLAG {
        Some(Spelling::Canonical)
    } else if arg == TIMEOUT_ALIAS {
        Some(Spelling::Deprecated)
    } else {
        None
    }
}

/// Which deprecated flags a mount's arguments used, so each warns once per mount.
#[derive(Default)]
struct Deprecated {
    timeout: bool,
    deny: bool,
}

impl Deprecated {
    fn report(&self) {
        for (used, alias, flag) in [
            (self.timeout, TIMEOUT_ALIAS, TIMEOUT_FLAG),
            (self.deny, DENY_ALIAS, DENY_FLAG),
        ] {
            if used {
                report(format_args!("{alias} is deprecated, use {flag}"));
            }
        }
    }
}

/// Why a bearer token must not be sent to a server URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BearerRefusal {
    UrlCredentials,
    PlainHttp,
}

/// Whether `url` embeds credentials as userinfo.
pub fn has_url_credentials(url: &url::Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

/// The mount's rule for sending a bearer token to `url`: not next to credentials embedded in the
/// URL, and over plain `http://` only to a loopback host.
pub fn bearer_refusal(url: &url::Url) -> Option<BearerRefusal> {
    if has_url_credentials(url) {
        return Some(BearerRefusal::UrlCredentials);
    }
    (url.scheme() == "http" && !is_loopback(url)).then_some(BearerRefusal::PlainHttp)
}

pub(crate) fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

// The first path lookup and the helper opening it are separate NFS requests.
// Give each a bounded head start over speculative work. No lookup waits on discovery.
// Taking a lease still leaves the RPC and the NFS result transfer on the critical path.
// Keep speculative process launches out of the first response budget.
const HANDOFF_BUDGET: Duration = Duration::from_millis(200);

struct DiscoverySlots {
    background: Arc<Semaphore>,
    requested: Option<Arc<Semaphore>>,
}

impl DiscoverySlots {
    fn new(progressive: bool) -> Self {
        let background = if progressive {
            // Keep two slots even on small hosts so a slow discovery cannot block all
            // background progress. One more slot is reserved for explicit demand.
            std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or_else(|error| {
                    report(format_args!("determining discovery parallelism: {error}"));
                    2
                })
                .clamp(2, RELEASING_DISCOVERIES - 1)
        } else {
            RELEASING_DISCOVERIES
        };
        Self {
            background: Arc::new(Semaphore::new(background)),
            requested: progressive.then(|| Arc::new(Semaphore::new(1))),
        }
    }

    // Taken for the first discoveries in server order, before their tasks run, so that task
    // polling order does not decide which servers start first. It is one of the background
    // slots, not an extra one, and no process starts before `hold` returns.
    fn reserve(&self) -> Option<OwnedSemaphorePermit> {
        self.requested.as_ref()?;
        // No slot left: the server queues for one like any later discovery.
        self.background.clone().try_acquire_owned().ok()
    }

    // A reserved slot waits out the handoff budget like a queued discovery, and is used at
    // once when the server's tools are requested.
    async fn hold(permit: OwnedSemaphorePermit, access: &Access) -> (OwnedSemaphorePermit, bool) {
        tokio::select! {
            biased;
            () = access.tools.notified() => (permit, true),
            () = tokio::time::sleep(HANDOFF_BUDGET) => (permit, false),
        }
    }

    async fn acquire(&self, demand: Option<&Access>) -> (OwnedSemaphorePermit, bool) {
        let background = self.background.clone().acquire_owned();
        if let (Some(access), Some(priority)) = (demand, &self.requested) {
            tokio::select! {
                biased;
                permit = async {
                    access.tools.notified().await;
                    priority.clone().acquire_owned().await
                } => (permit.expect("the priority slot stays open"), true),
                permit = async {
                    tokio::time::sleep(HANDOFF_BUDGET).await;
                    background.await
                } => (permit.expect("discovery slots stay open"), false),
            }
        } else {
            (background.await.expect("discovery slots stay open"), false)
        }
    }
}

pub struct Server {
    updates: Option<Arc<ToolUpdates>>,
    name: Option<String>,
    uri: String,
    resources: Vec<String>,
    tool_filter: ToolFilter,
    token_env: Option<String>,
    request_timeout: Option<Duration>,
    // Zero is an explicit "never", which a named server can use to override the mount default.
    idle_timeout: Option<Duration>,
    progressive_start: bool,
    pub(crate) lazy_start: bool,
    release_after_discovery: bool,
    // Shared by the servers a mount releases after discovery: caps how many discover at once.
    discovery_slots: Option<Arc<DiscoverySlots>>,
    token_command: Option<PathBuf>,
    #[cfg(unix)]
    token_file: Option<crate::token::TokenFile>,
    command: Vec<OsString>,
    policy_command: Option<(PathBuf, Duration)>,
    cache_dir: Option<PathBuf>,
    legacy_token_reported: std::sync::atomic::AtomicBool,
}

impl Server {
    fn label(&self) -> &str {
        self.name.as_deref().unwrap_or("MCP server")
    }

    fn parse(
        name: Option<String>,
        uri: &OsStr,
        mut options: &[OsString],
        mount_timeout: &mut Option<Duration>,
        mount_idle: &mut Option<Duration>,
        deprecated: &mut Deprecated,
    ) -> Result<Self> {
        let uri = uri.to_str().context("server URI must be UTF-8")?.into();
        let command_flag = if name.is_some() { "--command" } else { "--" };
        let mut server = Self {
            name,
            uri,
            resources: Vec::new(),
            tool_filter: ToolFilter::default(),
            token_env: None,
            request_timeout: None,
            idle_timeout: None,
            progressive_start: false,
            lazy_start: false,
            release_after_discovery: false,
            discovery_slots: None,
            token_command: None,
            #[cfg(unix)]
            token_file: None,
            command: Vec::new(),
            policy_command: None,
            cache_dir: None,
            legacy_token_reported: std::sync::atomic::AtomicBool::new(false),
            updates: None,
        };
        while !options.is_empty() {
            match options {
                [flag, ..] if timeout_flag(flag).is_some() => {
                    let timeout = if server.name.is_some() {
                        &mut server.request_timeout
                    } else {
                        &mut *mount_timeout
                    };
                    options = take_request_timeout(options, timeout, deprecated)?;
                }
                [flag, ..] if flag == IDLE_FLAG => {
                    let idle = if server.name.is_some() {
                        ensure!(
                            server.uri == "stdio://",
                            "{IDLE_FLAG} is only valid for stdio servers"
                        );
                        &mut server.idle_timeout
                    } else {
                        &mut *mount_idle
                    };
                    options = take_idle_timeout(options, idle)?;
                }
                [flag, value, tail @ ..] if flag == "--resource" => {
                    let resource = value.to_str().context("resource URI must be UTF-8")?;
                    server.resources.push(resource.into());
                    options = tail;
                }
                [flag, ..] if flag == "--allow-tool" || flag == DENY_FLAG || flag == DENY_ALIAS => {
                    let patterns = if flag == "--allow-tool" {
                        &mut server.tool_filter.allow
                    } else {
                        deprecated.deny |= flag == DENY_ALIAS;
                        &mut server.tool_filter.deny
                    };
                    let [_, value, tail @ ..] = options else {
                        bail!("{} requires a pattern", flag.to_string_lossy());
                    };
                    let pattern = value
                        .to_str()
                        .filter(|pattern| !pattern.is_empty())
                        .with_context(|| {
                            format!("{} requires a pattern", flag.to_string_lossy())
                        })?;
                    patterns.push(pattern.into());
                    options = tail;
                }
                [flag, tail @ ..] if flag == "--read-only-tools" => {
                    ensure!(!server.tool_filter.read_only, "duplicate --read-only-tools");
                    server.tool_filter.read_only = true;
                    options = tail;
                }
                [flag, value, tail @ ..]
                    if flag == "--bearer-token-env" && server.name.is_some() =>
                {
                    ensure!(
                        server.uri != "stdio://",
                        "--bearer-token-env is only valid for HTTP servers"
                    );
                    ensure!(server.token_env.is_none(), "duplicate --bearer-token-env");
                    let env = value
                        .to_str()
                        .context("environment variable name must be UTF-8")?;
                    ensure!(
                        !env.is_empty() && !env.contains(['=', '\0']),
                        "invalid bearer token environment variable name"
                    );
                    // Windows ignores case when reading and removing environment
                    // variables. Use the same key as the startup snapshot.
                    #[cfg(windows)]
                    let env = HIDDEN_TOKEN_ENVS
                        .into_iter()
                        .find(|key| key.eq_ignore_ascii_case(env))
                        .unwrap_or(env);
                    server.token_env = Some(env.into());
                    options = tail;
                }
                [flag, value, tail @ ..] if flag == "--bearer-token-file" => {
                    ensure!(
                        server.uri != "stdio://",
                        "--bearer-token-file is only valid for HTTP servers"
                    );
                    #[cfg(unix)]
                    {
                        ensure!(server.token_file.is_none(), "duplicate --bearer-token-file");
                        ensure!(!value.is_empty(), "--bearer-token-file requires a path");
                        server.token_file = Some(crate::token::TokenFile::new(value));
                        options = tail;
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = (value, tail);
                        bail!(
                            "--bearer-token-file is not supported on this platform; use --bearer-token-command"
                        );
                    }
                }
                [flag, ..] if flag == "--bearer-token-command" => {
                    ensure!(
                        server.uri != "stdio://",
                        "--bearer-token-command is only valid for HTTP servers"
                    );
                    ensure!(
                        server.token_command.is_none(),
                        "duplicate --bearer-token-command"
                    );
                    let [_, program, tail @ ..] = options else {
                        bail!("--bearer-token-command requires a program");
                    };
                    ensure!(
                        !program.is_empty(),
                        "--bearer-token-command requires a program"
                    );
                    server.token_command = Some(program.into());
                    options = tail;
                }
                [flag, command @ ..] if flag == command_flag => {
                    ensure!(
                        !command.is_empty() || server.name.is_none(),
                        "--command requires a program"
                    );
                    server.command = command.to_vec();
                    break;
                }
                _ => bail!("expected MCP server options"),
            }
        }
        ensure!(
            server.token_source_count() <= 1,
            "use only one of --bearer-token-env, --bearer-token-file and --bearer-token-command"
        );
        if server.uri != "stdio://" {
            let endpoint = url::Url::parse(&server.uri).context("invalid server URI")?;
            ensure!(
                matches!(endpoint.scheme(), "http" | "https"),
                "expected an http(s) endpoint or stdio://"
            );
        }
        if server.uri == "stdio://" {
            ensure!(
                !server.command.is_empty(),
                "stdio:// requires {command_flag} PROGRAM [ARGS...]"
            );
        } else {
            ensure!(
                server.command.is_empty(),
                "{command_flag} is only valid for stdio://"
            );
        }
        Ok(server)
    }

    // No cache directory (the library default), no readable working directory, or a credential
    // the cache cannot bind to: the server mounts without a cache. `token` is what
    // `bearer_token` resolved. A bearer token on an http(s) server binds each entry to the
    // token's keyed digest, on platforms that can keep the key file private. A token on a stdio
    // server, an unreadable token, HTTP Basic userinfo in the URL and a query string, which may
    // carry a credential, keep no cache.
    fn cache(&self, token: &Result<Option<Token>>) -> Option<Cache> {
        let dir = self.cache_dir.clone()?;
        let bearer = self.token_source_count() > 0 || matches!(token, Ok(Some(_)));
        let unbindable = self.uri == "stdio://" || cfg!(not(unix));
        if token.is_err() || self.url_credential() || (bearer && unbindable) {
            return None;
        }
        let cwd = std::env::current_dir().ok()?;
        let credential = if bearer {
            match catalog_cache::DigestKey::open(&dir) {
                Ok(key) => Some(Arc::new(key)),
                Err(error) => {
                    report(format_args!(
                        "catalog cache: no cache for {}: {error:#}",
                        self.label()
                    ));
                    return None;
                }
            }
        } else {
            None
        };
        Some(Cache {
            dir,
            key: catalog_cache::key(&self.uri, &self.command, Some(&cwd)),
            credential,
        })
    }

    fn has_token_file(&self) -> bool {
        #[cfg(unix)]
        return self.token_file.is_some();
        #[cfg(not(unix))]
        false
    }

    fn url_credential(&self) -> bool {
        url::Url::parse(&self.uri)
            .is_ok_and(|url| has_url_credentials(&url) || url.query().is_some())
    }

    fn token_source_count(&self) -> usize {
        #[cfg(unix)]
        let file = self.token_file.is_some();
        #[cfg(not(unix))]
        let file = false;
        [self.token_env.is_some(), file, self.token_command.is_some()]
            .into_iter()
            .filter(|set| *set)
            .count()
    }

    /// Refuse to send a bearer token where it can be read or doubled: over plain `http://` to a
    /// non-loopback host, or next to credentials embedded in the URL. `static_token` is a token
    /// already read from the environment. Runs before any connection.
    fn check_bearer_transport(&self, static_token: bool) -> Result<()> {
        if self.uri == "stdio://" || !(static_token || self.token_source_count() > 0) {
            return Ok(());
        }
        let label = self.label();
        let Ok(url) = url::Url::parse(&self.uri) else {
            return Ok(());
        };
        match bearer_refusal(&url) {
            Some(BearerRefusal::UrlCredentials) => bail!(
                "{label}: a bearer token cannot be combined with credentials in the server URL"
            ),
            Some(BearerRefusal::PlainHttp) => bail!(
                "{label}: refusing to send a bearer token over plain http to {}; use https (http is only allowed for loopback hosts)",
                url.host_str().unwrap_or("?")
            ),
            None => Ok(()),
        }
    }

    /// Fail at startup, before any network I/O, when the token file is unusable.
    /// Later requests read the file again, so a rotated token needs no remount.
    #[cfg(unix)]
    fn check_token_file(&self) -> Result<()> {
        if let Some(file) = &self.token_file {
            let label = self.label();
            file.read()
                .map(drop)
                .with_context(|| format!("bearer token for {label}"))?;
        }
        Ok(())
    }

    pub(crate) fn request_timeout(&self, default: Duration) -> Duration {
        self.request_timeout.unwrap_or(default)
    }

    /// Whether the parsed mount asked for `--progressive-start`.
    pub fn any_progressive_start(servers: &[Self]) -> bool {
        servers.iter().any(|server| server.progressive_start)
    }

    /// Whether this mount needs directory requests to trigger discovery.
    pub fn any_lazy_start(servers: &[Self]) -> bool {
        servers.iter().any(|server| server.lazy_start)
    }

    /// An independent owner cannot borrow a client's credentials or tool policy.
    #[cfg(target_os = "macos")]
    pub fn validate_owner(&self) -> Result<()> {
        ensure!(!self.lazy_start, "{LAZY_FLAG} requires a foreground mount");
        ensure!(
            !self.progressive_start,
            "{PROGRESSIVE_FLAG} requires a foreground mount"
        );
        ensure!(self.name.is_some(), "owner requires named servers");
        ensure!(
            self.tool_filter.read_only,
            "owner requires --read-only-tools on every server"
        );
        ensure!(
            self.token_env.is_none(),
            "owner requires a token command or file instead of --bearer-token-env"
        );
        Ok(())
    }

    /// How long this server may sit unused before it is stopped. Only a stdio server the mount
    /// started itself has one.
    fn idle_timeout(&self) -> Option<Duration> {
        self.idle_timeout
            .filter(|idle| !idle.is_zero() && self.uri == "stdio://")
    }

    /// Whether the mount stops this server after its first discovery. The idle stop is what
    /// gives a stdio server a process group of its own on every Unix, so a server without one
    /// is never released.
    fn releases_after_discovery(&self) -> bool {
        self.release_after_discovery && self.idle_timeout().is_some()
    }

    fn default_idle_timeout(&mut self, idle: Option<Duration>) {
        self.idle_timeout = self.idle_timeout.or(idle);
    }

    fn bearer_token(&self) -> Result<Option<Token>> {
        self.bearer_token_with(env_value)
    }

    fn bearer_token_with(
        &self,
        env_value: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Token>> {
        if self.token_command.is_some() || self.has_token_file() {
            // The command and the file are read per request; no copy is held here.
            Ok(None)
        } else if let Some(env) = &self.token_env {
            let token = env_value(env)
                .map(Token::new)
                .with_context(|| format!("reading bearer token from {env}"))?;
            ensure!(
                !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_graphic()),
                "invalid bearer token in {env}"
            );
            Ok(Some(token))
        } else if self.name.is_none() && self.uri != "stdio://" {
            let (token, legacy) = default_env_token(env_value);
            // The token is resolved at mount and again on every connect attempt.
            if legacy && !self.legacy_token_reported.swap(true, Ordering::Relaxed) {
                report(format_args!(
                    "{LEGACY_TOKEN_ENV} is deprecated, use {TOKEN_ENV}"
                ));
            }
            Ok(token.map(Token::new))
        } else {
            Ok(None)
        }
    }
}

/// A bearer token read from the environment, wiped when dropped.
type Token = zeroize::Zeroizing<String>;

#[derive(Clone)]
struct Cache {
    dir: PathBuf,
    key: catalog_cache::Key,
    // The key that binds entries to the server's bearer token, for a server that sends one.
    credential: Option<Arc<catalog_cache::DigestKey>>,
}

/// The default-token variables as they were at process start, each kept with its own name.
/// Set once by [`take_token_env`]; the one source for default and explicit
/// `--bearer-token-env` resolution of those names.
static SNAPSHOT: std::sync::OnceLock<Vec<(&'static str, zeroize::Zeroizing<String>)>> =
    std::sync::OnceLock::new();

/// The value of an environment variable: for a default-token name, the start-up snapshot when
/// [`take_token_env`] ran. Library callers that never called it read the live environment.
fn env_value(name: &str) -> Option<String> {
    match SNAPSHOT.get() {
        Some(snapshot) if HIDDEN_TOKEN_ENVS.contains(&name) => snapshot
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.to_string()),
        _ => std::env::var(name).ok(),
    }
}

/// Snapshot the default-token variables, then remove them from the process environment, so
/// nothing spawned later (`mount_nfs`, `fusermount3`, a helper) can inherit them. Servers still
/// read them: through the snapshot, as the default token or as a `--bearer-token-env` name.
/// The per-spawn scrubs stay as a second layer.
///
/// # Safety
///
/// Calls `std::env::remove_var`. Call it before any other thread or async runtime starts, and
/// only once, first thing in `main`.
pub unsafe fn take_token_env() {
    let taken = HIDDEN_TOKEN_ENVS
        .into_iter()
        .filter_map(|name| {
            std::env::var(name)
                .ok()
                .map(|value| (name, zeroize::Zeroizing::new(value)))
        })
        .collect();
    let _ = SNAPSHOT.set(taken);
    for name in HIDDEN_TOKEN_ENVS {
        if std::env::var_os(name).is_some() {
            // SAFETY: the caller guarantees the process is single-threaded.
            unsafe { std::env::remove_var(name) };
        }
    }
}

/// The default token and whether it came from the deprecated spelling. The new name wins.
fn default_env_token(get: impl Fn(&str) -> Option<String>) -> (Option<String>, bool) {
    match get(TOKEN_ENV) {
        Some(token) => (Some(token), false),
        None => {
            let token = get(LEGACY_TOKEN_ENV);
            let legacy = token.is_some();
            (token, legacy)
        }
    }
}

fn token_environment(servers: &[Server]) -> Arc<[String]> {
    HIDDEN_TOKEN_ENVS
        .into_iter()
        .map(str::to_owned)
        .chain(servers.iter().filter_map(|server| server.token_env.clone()))
        .collect()
}

pub(crate) fn command_policy(servers: &[Server]) -> Option<policy::CommandPolicy> {
    // The policy applies to the whole mount. The parser stores it once to
    // preserve parse_mount's existing return type and adapter call sites.
    let (program, timeout) = servers
        .iter()
        .find_map(|server| server.policy_command.as_ref())?;
    let server_names = servers.iter().map(|server| server.name.clone()).collect();
    Some(policy::CommandPolicy::new(
        program.clone(),
        *timeout,
        token_environment(servers),
        server_names,
    ))
}

fn take_request_timeout<'a>(
    args: &'a [OsString],
    timeout: &mut Option<Duration>,
    deprecated: &mut Deprecated,
) -> Result<&'a [OsString]> {
    let Some(spelling) = args.first().and_then(|arg| timeout_flag(arg)) else {
        return Ok(args);
    };
    deprecated.timeout |= spelling == Spelling::Deprecated;
    ensure!(timeout.is_none(), "duplicate {TIMEOUT_FLAG}");
    let invalid = || {
        format!(
            "{TIMEOUT_FLAG} requires positive seconds up to {}",
            MAX_REQUEST_TIMEOUT.as_secs()
        )
    };
    let [_, seconds, rest @ ..] = args else {
        bail!(invalid());
    };
    *timeout = Some(
        seconds
            .to_str()
            .and_then(|seconds| seconds.parse().ok())
            .filter(|seconds| *seconds > 0.0 && *seconds <= MAX_REQUEST_TIMEOUT.as_secs_f64())
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .filter(|seconds| !seconds.is_zero())
            .with_context(invalid)?,
    );
    Ok(rest)
}

fn take_idle_timeout<'a>(
    args: &'a [OsString],
    idle: &mut Option<Duration>,
) -> Result<&'a [OsString]> {
    ensure!(idle.is_none(), "duplicate {IDLE_FLAG}");
    let invalid = || {
        format!(
            "{IDLE_FLAG} requires seconds from 0 to {}",
            MAX_IDLE_TIMEOUT.as_secs()
        )
    };
    let [_, seconds, rest @ ..] = args else {
        bail!(invalid());
    };
    *idle = Some(
        seconds
            .to_str()
            .and_then(|seconds| seconds.parse::<f64>().ok())
            .filter(|seconds| (0.0..=MAX_IDLE_TIMEOUT.as_secs_f64()).contains(seconds))
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .with_context(invalid)?,
    );
    Ok(rest)
}

fn is_mount_timeout(flag: &OsStr) -> bool {
    timeout_flag(flag).is_some() || flag == IDLE_FLAG
}

// Whether `options` open with one or more timeout pairs that lead straight to `--server`.
fn timeouts_before_server(mut options: &[OsString]) -> bool {
    let mut pairs = 0;
    while let [flag, seconds, rest @ ..] = options
        && is_mount_timeout(flag)
        && seconds != "--"
        && seconds != "--resource"
        && seconds != "--bearer-token-command"
    {
        options = rest;
        pairs += 1;
    }
    pairs > 0 && matches!(options, [server, ..] if server == SERVER_FLAG)
}

struct LeadingOptions {
    timeout: Option<Duration>,
    idle: Option<Duration>,
    progressive: bool,
    lazy: bool,
    release: bool,
    policy: Option<PathBuf>,
    policy_timeout: Option<Duration>,
    cache_dir: Option<PathBuf>,
    sharing: ShareOptions,
}

fn leading_options<'a>(
    mut args: &'a [OsString],
    deprecated: &mut Deprecated,
) -> Result<(&'a [OsString], LeadingOptions)> {
    let mut timeout = None;
    let mut idle = None;
    let mut progressive = false;
    let mut lazy = false;
    let mut release = false;
    let mut policy = None;
    let mut policy_timeout = None;
    let mut cache_dir = None;
    let mut sharing = ShareOptions::default();
    // In the legacy named form the first token is a mountpoint, even if it
    // spells an option. In the single-server form the second token is positional.
    while !matches!(args, [_, flag, ..] if flag == SERVER_FLAG)
        && !matches!(args, [_, rest @ ..] if timeouts_before_server(rest))
    {
        match args {
            [flag, ..] if timeout_flag(flag).is_some() => {
                args = take_request_timeout(args, &mut timeout, deprecated)?;
            }
            [flag, ..] if flag == IDLE_FLAG => {
                args = take_idle_timeout(args, &mut idle)?;
            }
            [flag, tail @ ..] if flag == LAZY_FLAG => {
                ensure!(!lazy, "duplicate {LAZY_FLAG}");
                lazy = true;
                args = tail;
            }
            [flag, tail @ ..] if flag == PROGRESSIVE_FLAG => {
                ensure!(!progressive, "duplicate {PROGRESSIVE_FLAG}");
                progressive = true;
                args = tail;
            }
            [flag, tail @ ..] if flag == RELEASE_FLAG => {
                ensure!(!release, "duplicate {RELEASE_FLAG}");
                release = true;
                args = tail;
            }
            [flag, ..] if flag == "--policy-command" => {
                ensure!(policy.is_none(), "duplicate --policy-command");
                let [_, program, tail @ ..] = args else {
                    bail!("--policy-command requires a program");
                };
                ensure!(!program.is_empty(), "--policy-command requires a program");
                policy = Some(program.into());
                args = tail;
            }
            [flag, ..] if flag == "--cache-dir" => {
                ensure!(cache_dir.is_none(), "duplicate --cache-dir");
                let [_, value, tail @ ..] = args else {
                    bail!("--cache-dir requires a directory");
                };
                ensure!(!value.is_empty(), "--cache-dir requires a directory");
                cache_dir = Some(PathBuf::from(value));
                args = tail;
            }
            [flag, value, tail @ ..] if flag == SHARE_USER_FLAG || flag == SHARE_GROUP_FLAG => {
                let list = if flag == SHARE_USER_FLAG {
                    &mut sharing.users
                } else {
                    &mut sharing.groups
                };
                let name = value
                    .to_str()
                    .filter(|name| !name.is_empty())
                    .with_context(|| {
                        format!("{} requires a user name or uid", flag.to_string_lossy())
                    })?;
                list.push(name.into());
                args = tail;
            }
            [flag, ..] if flag == SHARE_USER_FLAG || flag == SHARE_GROUP_FLAG => {
                bail!("{} requires a user name or uid", flag.to_string_lossy())
            }
            [flag, ..] if flag == "--policy-timeout" => {
                const INVALID_TIMEOUT: &str =
                    "--policy-timeout requires positive seconds up to 300";
                ensure!(policy_timeout.is_none(), "duplicate --policy-timeout");
                let [_, seconds, tail @ ..] = args else {
                    bail!(INVALID_TIMEOUT);
                };
                policy_timeout = Some(
                    seconds
                        .to_str()
                        .and_then(|seconds| seconds.parse::<f64>().ok())
                        .filter(|&seconds| seconds <= 300.0)
                        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                        .filter(|seconds| !seconds.is_zero())
                        .context(INVALID_TIMEOUT)?,
                );
                args = tail;
            }
            _ => break,
        }
    }
    Ok((
        args,
        LeadingOptions {
            timeout,
            idle,
            progressive,
            lazy,
            release,
            policy,
            policy_timeout,
            cache_dir,
            sharing,
        },
    ))
}

/// Check arguments for `scripts/mount` without emitting deprecation warnings.
/// The mount itself reports them once.
pub fn parse_mountpoint(args: &[OsString]) -> Result<&Path> {
    Ok(parse_mount_options(args, &mut Deprecated::default())?.0)
}

/// Parse shared mount arguments, including the mount-wide policy, and return the default
/// deadline for resource and tool requests. A named server can override the deadline in its
/// options before `--command`.
pub fn parse_mount(
    args: &[OsString],
) -> Result<(&Path, Vec<Server>, Duration, Option<ShareUsers>)> {
    let mut deprecated = Deprecated::default();
    let parsed = parse_mount_options(args, &mut deprecated)?;
    deprecated.report();
    Ok(parsed)
}

fn parse_mount_options<'a>(
    args: &'a [OsString],
    deprecated: &mut Deprecated,
) -> Result<(&'a Path, Vec<Server>, Duration, Option<ShareUsers>)> {
    let (
        args,
        LeadingOptions {
            mut timeout,
            mut idle,
            progressive,
            lazy,
            release,
            policy,
            policy_timeout,
            cache_dir,
            sharing,
        },
    ) = leading_options(args, deprecated)?;
    ensure!(
        !lazy || cfg!(any(target_os = "linux", target_os = "macos")),
        "{LAZY_FLAG} requires Linux or macOS"
    );
    ensure!(
        !lazy || (!release && !progressive),
        "{LAZY_FLAG} cannot be combined with {RELEASE_FLAG} or {PROGRESSIVE_FLAG}"
    );
    ensure!(
        !lazy || (sharing.users.is_empty() && sharing.groups.is_empty()),
        "{LAZY_FLAG} requires a private mount"
    );
    let share = if sharing.users.is_empty() && sharing.groups.is_empty() {
        None
    } else {
        Some(crate::share::parse_share_users(
            &sharing.users,
            &sharing.groups,
        )?)
    };
    ensure!(
        policy_timeout.is_none() || policy.is_some(),
        "--policy-timeout requires --policy-command"
    );
    let policy = policy.map(|program| {
        (
            program,
            policy_timeout.unwrap_or(policy::DEFAULT_COMMAND_TIMEOUT),
        )
    });
    let [first, options @ ..] = args else {
        bail!("expected MCP server options");
    };
    let mut named_options = options;
    if timeouts_before_server(options) {
        while let [flag, ..] = named_options
            && is_mount_timeout(flag)
        {
            named_options = if flag == IDLE_FLAG {
                take_idle_timeout(named_options, &mut idle)?
            } else {
                take_request_timeout(named_options, &mut timeout, deprecated)?
            };
        }
    }
    if let [flag, specs @ ..] = named_options
        && flag == SERVER_FLAG
    {
        let mut names = HashSet::new();
        let mut servers = Vec::new();
        for spec in specs.split(|arg| arg == SERVER_FLAG) {
            let [name, uri, options @ ..] = spec else {
                bail!("--server requires NAME and URI");
            };
            let name = name.to_str().context("server name must be UTF-8")?;
            ensure!(!name.is_empty(), "server name must not be empty");
            ensure!(names.insert(name), "duplicate server name {name}");
            servers.push(Server::parse(
                Some(name.into()),
                uri,
                options,
                &mut timeout,
                &mut idle,
                deprecated,
            )?);
        }
        ensure!(
            !progressive || (servers.len() > 1 && share.is_none()),
            "{PROGRESSIVE_FLAG} requires a private mount with multiple named servers"
        );
        servers[0].progressive_start = progressive;
        servers[0].policy_command = policy;
        for server in &mut servers {
            server.cache_dir = cache_dir.clone();
            server.lazy_start = lazy;
            server.release_after_discovery = release;
            server.default_idle_timeout(idle);
        }
        return Ok((
            Path::new(first),
            servers,
            timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT),
            share,
        ));
    }
    ensure!(
        !progressive,
        "{PROGRESSIVE_FLAG} requires multiple named servers"
    );
    let [mount, options @ ..] = options else {
        bail!("expected MCP server options");
    };
    let mut server = Server::parse(None, first, options, &mut timeout, &mut idle, deprecated)?;
    server.policy_command = policy;
    server.cache_dir = cache_dir;
    server.lazy_start = lazy;
    server.release_after_discovery = release;
    server.default_idle_timeout(idle);
    Ok((
        Path::new(mount),
        vec![server],
        timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT),
        share,
    ))
}

/// Give every server without `--cache-dir` the operating system's default catalog
/// cache directory. A system without a default keeps no cache. The mount adapters
/// call this after [`parse_mount`]; library callers decide for themselves.
pub fn apply_default_cache_dir(servers: &mut [Server]) {
    let Some(default) = catalog_cache::default_dir() else {
        report(format_args!(
            "catalog cache: no default cache directory on this system, mounting without a cache"
        ));
        return;
    };
    for server in servers {
        if server.cache_dir.is_none() {
            server.cache_dir = Some(default.clone());
        }
    }
}

struct Started {
    tree: tree::Tree,
    name: Option<String>,
    supervisor: Arc<Supervisor<Live>>,
    retry: Option<Retry>,
}

/// A startup stopped by a cancel signal: not a server failure, so nothing is reported for it.
#[derive(Debug)]
struct StartupCancelled;

impl std::fmt::Display for StartupCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("startup cancelled")
    }
}

impl std::error::Error for StartupCancelled {}

/// A server's connection settings, kept for the life of the mount. Credentials are read again
/// on every attempt, so a reconnect to a server that has a namespace uses a rotated token.
struct Connector {
    server: Server,
    token_envs: Arc<[String]>,
    cache: Option<Cache>,
}

impl Connector {
    fn label(&self) -> String {
        self.server.label().to_owned()
    }

    // Held for the whole of a discovery that ends in releasing the server. A cancelled mount
    // drains the queue fast: a discovery that starts after the cancel stops before it spawns a
    // process.
    async fn discovery_slot(
        &self,
        demand: Option<&Access>,
        reserved: Option<OwnedSemaphorePermit>,
    ) -> (Option<OwnedSemaphorePermit>, bool) {
        let Some(slots) = &self.server.discovery_slots else {
            return (None, false);
        };
        let (permit, requested) = match (reserved, demand) {
            (Some(permit), Some(access)) => DiscoverySlots::hold(permit, access).await,
            _ => slots.acquire(demand).await,
        };
        (Some(permit), requested)
    }

    fn reserve_slot(&self) -> Option<OwnedSemaphorePermit> {
        self.server.discovery_slots.as_ref()?.reserve()
    }

    fn auth<'a>(&self, token: Option<&'a str>) -> Option<credential::Auth<'a>> {
        if let Some(program) = &self.server.token_command {
            return Some(credential::Auth::Command(credential::TokenCommand::new(
                program.clone(),
                self.token_envs.clone(),
            )));
        }
        #[cfg(unix)]
        if let Some(file) = &self.server.token_file {
            return Some(credential::Auth::File(file.clone()));
        }
        token.map(credential::Auth::Static)
    }

    // The stored recording, if it was fetched with the credential this server would send now.
    // A credential that cannot be read means no replay.
    async fn replayable(&self, cache: &Cache) -> Option<catalog_cache::Entry> {
        let entry = catalog_cache::load(&cache.dir, &cache.key)?;
        let current = match (&cache.credential, entry.credential) {
            (None, None) => true,
            (Some(key), Some(stored)) => match self.digest(key).await {
                Ok(current) => current == stored,
                Err(error) => {
                    report(format_args!(
                        "catalog cache: not replaying {}: {error:#}",
                        self.label()
                    ));
                    false
                }
            },
            _ => false,
        };
        current.then_some(entry)
    }

    async fn digest(&self, key: &catalog_cache::DigestKey) -> Result<catalog_cache::Digest> {
        let token = self.server.bearer_token()?;
        self.auth(token.as_ref().map(|token| token.as_str()))
            .context("the server has no bearer token")?
            .digest(key)
            .await
    }

    // Records what the requests of one session carry and are answered with, for a server whose
    // cache entry is bound to a bearer token.
    fn ledger(&self) -> Option<Arc<credential::Ledger>> {
        let key = self.cache.as_ref()?.credential.clone()?;
        Some(Arc::new(credential::Ledger::new(key)))
    }

    // Open a session outside a discovery: the first call after a replayed mount, or a restart. A
    // 401 or 403 on the way drops the cached catalog, so a token the server revoked without
    // changing it does not keep replaying. The ledger stays with the session, for the
    // revalidation that follows.
    async fn reopen(&self) -> Result<(mcp::Connected, Option<Arc<credential::Ledger>>)> {
        let ledger = self.ledger();
        let connected = self.open(ledger.clone()).await;
        if let Some(cache) = &self.cache {
            settle(cache, &self.label(), ledger.as_deref(), None);
        }
        Ok((connected?, ledger))
    }

    async fn open(&self, ledger: Option<Arc<credential::Ledger>>) -> Result<mcp::Connected> {
        let label = self.label();
        let connecting = || format!("connecting to {label}");
        #[cfg(unix)]
        self.server.check_token_file().with_context(connecting)?;
        let token = self.server.bearer_token().with_context(connecting)?;
        self.server
            .check_bearer_transport(token.is_some())
            .with_context(connecting)?;
        let auth = self.auth(token.as_ref().map(|token| token.as_str()));
        if let Some(updates) = &self.server.updates
            && (self.server.url_credential() || (auth.is_some() && ledger.is_none()))
        {
            // Never treat an authenticated connection without a ledger as anonymous,
            // even if a later reconnect happens to carry no token.
            updates.untracked.store(true, Ordering::Release);
        }
        mcp::connect(
            &self.server.uri,
            &self.server.command,
            auth,
            &self.token_envs,
            ledger,
            mcp::TransportOptions {
                idle_stop: self.server.idle_timeout().is_some(),
            },
        )
        .await
        .with_context(connecting)
    }

    fn failure(&self, error: &anyhow::Error) -> StartFailure {
        let failure = StartFailure::new(redact_endpoint(format!("{error:#}"), &self.server.uri));
        match self.refused_message(error) {
            Some(message) => failure.with_message(format!("oxmcp: {message}")),
            None => failure,
        }
    }

    // The scheme, host and port only: the URL's path, query and userinfo can carry a credential.
    fn refused_message(&self, error: &anyhow::Error) -> Option<String> {
        let url = url::Url::parse(&self.server.uri).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        error.downcast_ref::<mcp::ConnectionRefused>()?;
        Some(format!(
            "{} is not running: nothing listens at {}://{}:{} (connection refused)",
            self.label(),
            url.scheme(),
            url.host_str()?,
            url.port_or_known_default()?
        ))
    }
}

/// How a catalog fetched from a started server compares with the catalog the mount shows.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CatalogState {
    Unchecked,
    Revalidating,
    Current,
    Changed,
    Failed(String),
}

pub(crate) struct ToolUpdates {
    mount: Arc<std::sync::OnceLock<Weak<Vfs>>>,
    // Pin the first published catalog, not the first connection after a cache hit.
    credential: std::sync::OnceLock<Option<catalog_cache::Digest>>,
    untracked: AtomicBool,
    // Background refreshes share the connection. Callers must not queue behind them.
    refresh: tokio::sync::Mutex<()>,
    sequence: AtomicU64,
    slots: Arc<Semaphore>,
    pub(crate) server: usize,
    pub(crate) paths: tree::Paths,
    pub(crate) form: ToolForm,
    pub(crate) filter: ToolFilter,
}

impl ToolUpdates {
    fn begin(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn pin_discovery(&self, ledger: Option<&credential::Ledger>) {
        let binding = match ledger.map(credential::Ledger::outcome) {
            None => None,
            Some(credential::Outcome::Bound(actual)) => Some(actual),
            _ => return,
        };
        // An earlier accepted catalog keeps its original binding.
        let _ = self.credential.set(binding);
    }

    fn accepts(&self, ledger: Option<&credential::Ledger>) -> bool {
        if self.untracked.load(Ordering::Acquire) {
            return false;
        }
        match (
            self.credential.get(),
            ledger.map(credential::Ledger::outcome),
        ) {
            (Some(None), None) => true,
            (Some(Some(expected)), Some(credential::Outcome::Bound(actual))) => *expected == actual,
            _ => false,
        }
    }

    fn apply<'a>(
        &self,
        entries: impl Iterator<Item = &'a serde_json::Value>,
        stopped: &Arc<AtomicBool>,
        sequence: u64,
    ) -> Result<bool> {
        let Some(vfs) = self.mount.get().and_then(Weak::upgrade) else {
            return Ok(false);
        };
        let publication = vfs.publishing.lock().unwrap();
        if publication.closed || stopped.load(Ordering::Acquire) {
            return Ok(false);
        }
        let Some(current) = vfs.supervisors[self.server].link() else {
            return Ok(false);
        };
        let mut background = current.background.lock().unwrap();
        if !Arc::ptr_eq(stopped, &background.stopped) || sequence <= background.published {
            return Ok(false);
        }
        let (next, changed) =
            vfs.view()
                .refresh_tools(self, entries, publication.pending.is_none())?;
        // An unchanged listing also supersedes older responses still in flight.
        background.published = sequence;
        if let Some(checked) = &mut background.checked {
            *checked = tokio::time::Instant::now();
        }
        if let Some(next) = next {
            vfs.catalog.send_replace(Arc::new(next));
        }
        Ok(changed)
    }
}

/// A cached server's first start re-fetches the mounted catalog behind the first call.
struct Revalidation {
    connector: Arc<Connector>,
    cache: Cache,
    // What the mounted tree shows. A server that failed at mount has none until a retry
    // installs its catalog.
    mounted: std::sync::Mutex<Option<mcp::RecordingDigest>>,
    // Only a deferred first discovery pays its own projection before publishing through
    // this path. Credit its permanent charges, never another reader or a scoped script.
    initial_cost: std::sync::OnceLock<(usize, usize)>,
    template: tree::Paths,
    tools: ToolForm,
    // The servers of the mount that read this cache file, and the lock for replacing it. A stop
    // waits for the lock, so it waits for a replacement in flight.
    file: Arc<tree::CacheFile>,
}

impl Revalidation {
    fn new(
        connector: Arc<Connector>,
        cache: Cache,
        mounted: Option<mcp::RecordingDigest>,
        template: tree::Paths,
        tools: ToolForm,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this: &std::sync::Weak<Self>| {
            let file = template.register(&cache.key.to_string(), this.clone());
            Self {
                connector,
                cache,
                mounted: std::sync::Mutex::new(mounted),
                initial_cost: Default::default(),
                template,
                tools,
                file,
            }
        })
    }

    async fn fetch(&self, client: &mcp::Client) -> Result<mcp::Recording> {
        let server = &self.connector.server;
        let source = mcp::Source::live(client.clone())?;
        // The fetch charges budgets of its own: what the mount already charged is not its to use.
        tokio::time::timeout(
            mcp::TIMEOUT,
            mcp::catalog(
                server.label(),
                &source,
                &server.resources,
                &server.tool_filter,
                &self.tools,
                self.template.restarted()?,
            ),
        )
        .await
        .context("timed out")??;
        Ok(source.into_recording())
    }

    // A server that sends a bearer token keeps the file bound to the token every request of
    // `ledger` carried. A fetch that was refused, or that used more than one token, leaves the
    // file as it is or drops it, as `bind` says.
    async fn run(
        self: &Arc<Self>,
        client: &mcp::Client,
        ledger: Option<&credential::Ledger>,
        stopped: &Arc<AtomicBool>,
    ) -> Result<CatalogState> {
        let listing = self
            .connector
            .server
            .updates
            .as_ref()
            .map(|u| (u, u.begin()));
        let fetched = self.fetch(client).await;
        let credential = bind(
            &self.cache,
            &self.connector.label(),
            ledger,
            fetched.is_ok(),
        );
        let recording = fetched?;
        let fresh = recording.mounted_digest(listing.is_some());
        let mut changed = *self.mounted.lock().unwrap() != Some(fresh);
        let Some(credential) = credential else {
            return Ok(CatalogState::Changed);
        };
        if let Some((updates, sequence)) = listing {
            if !updates.accepts(ledger) {
                return Ok(CatalogState::Changed);
            }
            changed |= updates.apply(recording.tools(), stopped, sequence)?;
        }
        self.publish(credential, recording, stopped).await?;
        Ok(if changed {
            CatalogState::Changed
        } else {
            CatalogState::Current
        })
    }

    // The file is replaced once, for every server that reads it: each of them first sets aside
    // what the catalog takes in its own projection, and all of it is given back if one cannot,
    // the write fails or the session was stopped. A file that already holds the catalog under
    // `credential` is left alone, with the reservations as they are.
    async fn publish(
        self: &Arc<Self>,
        credential: Option<catalog_cache::Digest>,
        recording: mcp::Recording,
        stopped: &Arc<AtomicBool>,
    ) -> Result<()> {
        let fresh = recording.digest();
        let guard = Arc::clone(&self.file.publishing).lock_owned().await;
        let (dir, key) = (self.cache.dir.clone(), self.cache.key.clone());
        let stored = {
            let (dir, key) = (dir.clone(), key.clone());
            tokio::task::spawn_blocking(move || {
                catalog_cache::load(&dir, &key)
                    .map(|stored| (stored.credential, stored.recording.digest()))
            })
            .await?
        };
        if stored != Some((credential, fresh)) {
            let mut growth = Vec::new();
            for reader in self.file.readers() {
                growth.extend(reader.reserve(&recording).await?);
            }
            let stopped = Arc::clone(stopped);
            // The write runs on after an abort, holding the guard and the reservations.
            tokio::task::spawn_blocking(move || {
                let _guard = guard;
                // A stopped session records nothing: its stop waits for the guard, and the next
                // session's fetch is newer.
                if !stopped.load(Ordering::Acquire) {
                    catalog_cache::store(&dir, &key, credential, &recording)?;
                    growth.into_iter().for_each(tree::Growth::commit);
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;
        }
        Ok(())
    }
}

impl tree::Reader for Revalidation {
    // The cost is that of the recording replayed as the next mount will replay it: the same
    // content can cost more or less than what was fetched, since pagination cursors count
    // against the budget.
    fn reserve(
        &self,
        recording: &mcp::Recording,
    ) -> futures::future::BoxFuture<'_, Result<Option<tree::Growth>>> {
        let source = mcp::Source::replay(recording.clone());
        Box::pin(async move {
            let server = &self.connector.server;
            let paths = self.template.restarted()?;
            let (budget, attempt) = (paths.bytes.clone(), paths.reservation());
            let before = budget.remaining();
            let tree = mcp::catalog(
                server.label(),
                &source,
                &server.resources,
                &server.tool_filter,
                &self.tools,
                paths,
            )
            .await?;
            // A catalog the mount could not finish building is not worth recording. The tree
            // lives until the cost is read, because its search script is charged only while it does.
            let mounted = finalize(vec![(server.name.clone(), tree)], &self.tools)?;
            let cost = before - budget.remaining();
            drop(mounted);
            if self.template.mount_servers() < 2 {
                return Ok(None);
            }
            let (bytes, nodes) = self.initial_cost.get().copied().unwrap_or_default();
            self.template
                .reserve_growth(
                    cost.saturating_sub(bytes),
                    attempt.nodes().saturating_sub(nodes),
                )
                .map(Some)
        })
    }
}

/// Tasks that belong to one session: they end with it, whether it is stopped or replaced.
#[derive(Default)]
struct Background {
    stopped: Arc<AtomicBool>,
    tasks: Vec<AbortHandle>,
    published: u64,
    checked: Option<tokio::time::Instant>,
}

impl Background {
    fn abort(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.checked = None;
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

/// A running MCP session as the supervisor keeps it.
pub(crate) struct Live {
    updates: Option<Arc<ToolUpdates>>,
    label: String,
    client: mcp::Client,
    cache: crate::cache::Cache,
    session: std::sync::Mutex<Option<mcp::Session>>,
    guard: crate::stdio::IdleGuard,
    expired: Option<Arc<AtomicBool>>,
    revalidation: Option<Arc<Revalidation>>,
    // What this session's requests carried and were answered with, which binds a revalidation.
    ledger: Option<Arc<credential::Ledger>>,
    catalog: watch::Sender<CatalogState>,
    definition_change: std::sync::Mutex<Option<String>>,
    background: std::sync::Mutex<Background>,
}

impl Live {
    fn new(
        connector: &Connector,
        connected: mcp::Connected,
        revalidation: Option<Arc<Revalidation>>,
        ledger: Option<Arc<credential::Ledger>>,
    ) -> Arc<Self> {
        let session = connected.session;
        Arc::new(Self {
            label: connector.label(),
            updates: connector.server.updates.clone(),
            client: session.peer().clone(),
            cache: session.service().clone(),
            background: std::sync::Mutex::new(Background {
                stopped: Arc::default(),
                tasks: mcp::watch_changes(&session, connector.server.updates.is_some()),
                published: 0,
                checked: None,
            }),
            session: std::sync::Mutex::new(Some(session)),
            guard: connected.guard,
            expired: connected.expired,
            revalidation,
            ledger,
            catalog: watch::Sender::new(CatalogState::Unchecked),
            definition_change: std::sync::Mutex::new(None),
        })
    }

    pub(crate) fn pin_installed_catalog(&self) {
        if let Some(updates) = &self.updates {
            updates.pin_discovery(self.ledger.as_deref());
        }
    }

    pub(crate) fn refresh_if_due(&self) {
        let mut background = self.background.lock().unwrap();
        if let Some(checked) = &mut background.checked
            && checked.elapsed() >= crate::cache::TTL
            && !self.is_closed()
        {
            *checked = tokio::time::Instant::now();
            self.cache.tools_changed.notify_one();
        }
    }

    fn follow(self: &Arc<Self>) {
        let Some(updates) = self.updates.clone().filter(|_| {
            self.client
                .peer_info()
                .is_some_and(|info| info.capabilities.tools.is_some())
        }) else {
            return;
        };
        let mut background = self.background.lock().unwrap();
        if background.stopped.load(Ordering::Acquire) {
            return;
        }
        // The first call on a cached connection belongs to the full revalidation.
        if self.revalidation.is_none() {
            background.checked = Some(tokio::time::Instant::now());
        }
        let signal = Arc::clone(&self.cache.tools_changed);
        let client = self.client.clone();
        let ledger = self.ledger.clone();
        let stopped = Arc::clone(&background.stopped);
        let live = Arc::downgrade(self);
        let task = tokio::spawn(async move {
            loop {
                signal.notified().await;
                let _refresh = updates.refresh.lock().await;
                let _slot = updates
                    .slots
                    .acquire()
                    .await
                    .expect("the mount keeps refresh slots open");
                let refresh = async {
                    if !updates.accepts(ledger.as_deref()) {
                        return Ok(true);
                    }
                    let sequence = updates.begin();
                    let entries = mcp::live_tools(&client).await?;
                    if !updates.accepts(ledger.as_deref()) {
                        return Ok(true);
                    }
                    updates.apply(entries.iter(), &stopped, sequence)
                };
                let outcome = tokio::time::timeout(mcp::TIMEOUT, refresh).await;
                let Some(live) = live.upgrade() else { return };
                match outcome {
                    Ok(Ok(false)) => {}
                    Ok(Ok(true)) => {
                        live.catalog.send_replace(CatalogState::Changed);
                    }
                    _ => report(format_args!("{}: could not refresh tools", live.label)),
                }
            }
        });
        background.tasks.push(task.abort_handle());
    }

    // Check the specific tool on the leased connection after policy approval. A server
    // can change a definition without reconnecting or sending a list change notification.
    pub(crate) async fn verify_definition(
        &self,
        name: &str,
        expected: &str,
        description: Option<&[u8]>,
    ) -> Result<()> {
        let listing = self.updates.as_ref().and_then(|updates| {
            let background = self.background.lock().unwrap();
            background.checked?;
            Some((updates, updates.begin(), Arc::clone(&background.stopped)))
        });
        let entries = mcp::live_tools(&self.client).await?;
        if let Some((updates, sequence, stopped)) = listing {
            let refreshed = if updates.accepts(self.ledger.as_deref()) {
                updates.apply(entries.iter(), &stopped, sequence)
            } else {
                Ok(true)
            };
            match refreshed {
                Ok(false) => {}
                Ok(true) => {
                    self.catalog.send_replace(CatalogState::Changed);
                }
                Err(_) => report(format_args!("{}: could not refresh tools", self.label)),
            }
        }
        let reason = match mcp::selected_tool(&entries, name) {
            Ok(Some(tool)) if tree::tool_definition(tool)? == expected => return Ok(()),
            Ok(Some(tool)) if tool["description"].as_str().map(str::as_bytes) != description => {
                "tool definition changed (description)"
            }
            Ok(Some(_)) => "tool definition changed",
            Ok(None) => "tool missing",
            Err(_) => "invalid or ambiguous tool listing",
        };
        let detail = format!(
            "{}: {reason}. Refresh the mount or group catalog.",
            tree::component(name)
        );
        *self.definition_change.lock().unwrap() = Some(detail.clone());
        bail!("{detail}")
    }

    pub(crate) async fn call_tool(
        &self,
        name: &str,
        arguments: serde_json::Map<String, serde_json::Value>,
        deadline: Duration,
        cancelled: Option<tokio::sync::oneshot::Receiver<()>>,
        reservation: Option<OwnedSemaphorePermit>,
    ) -> Result<rmcp::model::CallToolResult, mcp::InvocationError> {
        use rmcp::service::ServiceError;
        let result = mcp::call_tool(
            &self.client,
            name,
            arguments,
            deadline,
            cancelled,
            reservation,
        )
        .await;
        // A lost HTTP reply can leave the worker alive on an expired session.
        // Retire it for the next lease. Never retry a possibly dispatched call.
        if let Some(expired) = &self.expired
            && matches!(
                &result,
                Err(mcp::InvocationError {
                    source: ServiceError::TransportClosed | ServiceError::TransportSend(_),
                    ..
                })
            )
        {
            expired.store(true, Ordering::Release);
        }
        result
    }

    pub(crate) fn client(&self) -> &mcp::Client {
        &self.client
    }

    pub(crate) fn cache(&self) -> &crate::cache::Cache {
        &self.cache
    }

    // Waits until the revalidation has begun its fetch or ended.
    #[cfg(test)]
    pub(crate) async fn fetching(&self) {
        self.catalog
            .subscribe()
            .wait_for(|state| *state != CatalogState::Unchecked)
            .await
            .expect("the live session owns its sender");
    }

    #[cfg(test)]
    pub(crate) async fn revalidated(&self) {
        self.catalog
            .subscribe()
            .wait_for(|state| {
                matches!(
                    state,
                    CatalogState::Current | CatalogState::Changed | CatalogState::Failed(_)
                )
            })
            .await
            .expect("the live session owns its sender");
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.background.lock().unwrap().abort();
    }
}

const REMOUNT_NOTE: &str = "catalog changed: remount to apply";

impl Link for Live {
    fn is_closed(&self) -> bool {
        self.client.is_transport_closed()
            || self
                .expired
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.background.lock().unwrap().abort();
            if let Some(revalidation) = &self.revalidation {
                // A cache replacement already begun finishes before the session goes.
                drop(revalidation.file.publishing.lock().await);
            }
            let session = self.session.lock().unwrap().take();
            let Some(session) = session else {
                return Ok(());
            };
            session
                .cancel()
                .await
                .map(drop)
                .map_err(|error| format!("closing {}: {error:#}", self.label))
        })
    }

    fn ready(self: &Arc<Self>, lease: Lease<Self>) {
        // A change notification can arrive while the first call is still running.
        self.follow();
        let Some(revalidation) = self.revalidation.clone() else {
            return;
        };
        let mut background = self.background.lock().unwrap();
        if background.stopped.load(Ordering::Acquire) {
            return;
        }
        let stopped = Arc::clone(&background.stopped);
        let task = tokio::spawn(async move {
            // The first call comes first: a server that answers one request at a time would
            // hold it up behind a discovery sent ahead of it. A connection that is replaced
            // meanwhile leaves its successor to check.
            if !lease.behind_calls().await {
                return;
            }
            let _refresh = match &lease.updates {
                Some(updates) => Some(updates.refresh.lock().await),
                None => None,
            };
            lease.catalog.send_replace(CatalogState::Revalidating);
            let state = match revalidation
                .run(lease.client(), lease.ledger.as_deref(), &stopped)
                .await
            {
                Ok(state) => state,
                Err(error) => {
                    let text = format!("{error:#}");
                    CatalogState::Failed(redact_endpoint(text, &revalidation.connector.server.uri))
                }
            };
            if let CatalogState::Failed(error) = &state {
                report(format_args!(
                    "catalog cache: could not revalidate {}: {error}",
                    lease.label
                ));
            }
            lease.background.lock().unwrap().checked = Some(tokio::time::Instant::now());
            lease.catalog.send_replace(state);
        });
        background.tasks.push(task.abort_handle());
    }

    fn note(&self) -> Option<String> {
        let change = self.definition_change.lock().unwrap().clone();
        let background = match &*self.catalog.borrow() {
            CatalogState::Unchecked | CatalogState::Current => None,
            CatalogState::Revalidating => Some("revalidating catalog".to_owned()),
            CatalogState::Changed => Some(REMOUNT_NOTE.to_owned()),
            CatalogState::Failed(error) => Some(format!("catalog revalidation failed: {error}")),
        };
        match (change, background) {
            (Some(detail), Some(note)) => Some(format!("{detail} - {note}")),
            (detail, note) => detail.or(note),
        }
    }

    fn cold_note(&self) -> Option<&'static str> {
        matches!(*self.catalog.borrow(), CatalogState::Changed).then_some(REMOUNT_NOTE)
    }

    fn idle_hold(&self) -> Option<String> {
        self.guard.held()
    }
}

fn supervise(
    connector: Arc<Connector>,
    initial: Result<Option<Arc<Live>>, String>,
    revalidation: Option<Arc<Revalidation>>,
) -> Arc<Supervisor<Live>> {
    let idle = connector.server.idle_timeout();
    let connect = Arc::new(
        move || -> BoxFuture<'static, Result<Arc<Live>, StartFailure>> {
            let connector = Arc::clone(&connector);
            let revalidation = revalidation.clone();
            Box::pin(async move {
                connector
                    .reopen()
                    .await
                    .map(|(connected, ledger)| {
                        Live::new(&connector, connected, revalidation, ledger)
                    })
                    .map_err(|error| connector.failure(&error))
            })
        },
    );
    Supervisor::new(connect, initial, idle)
}

/// What a server's start settles before any live discovery: a catalog replayed from its cache,
/// or the connection settings a live discovery needs.
enum Prepared {
    Ready(Started),
    Cold(Cold),
}

struct Cold {
    connector: Arc<Connector>,
    paths: tree::Paths,
    template: Option<tree::Paths>,
}

fn revalidation_for(
    connector: &Arc<Connector>,
    template: Option<tree::Paths>,
    tools: &ToolForm,
    mounted: Option<mcp::RecordingDigest>,
) -> Option<Arc<Revalidation>> {
    let cache = connector.cache.clone()?;
    Some(Revalidation::new(
        Arc::clone(connector),
        cache,
        mounted,
        template?,
        tools.clone(),
    ))
}

async fn start_server(
    server: Server,
    token_envs: Arc<[String]>,
    mut cancelled: watch::Receiver<()>,
    tools: &ToolForm,
    paths: tree::Paths,
) -> Result<Started> {
    match prepare_server(server, token_envs, tools, paths).await? {
        Prepared::Ready(started) => Ok(started),
        Prepared::Cold(cold) => discover_server(cold, &mut cancelled, tools).await,
    }
}

// Replays the server's validated cache entry, if it has one. A missing or rejected entry never
// makes a tool callable: the server stays `Cold` for a live discovery.
async fn prepare_server(
    server: Server,
    token_envs: Arc<[String]>,
    tools: &ToolForm,
    paths: tree::Paths,
) -> Result<Prepared> {
    let name = server.name.clone();
    let cache = server.cache(&server.bearer_token());
    let replay = cache.as_ref().map(|_| paths.for_replay());
    let template = cache.as_ref().map(|_| paths.restarted()).transpose()?;
    let connector = Arc::new(Connector {
        server,
        token_envs,
        cache: cache.clone(),
    });
    let label = connector.label();
    if let (Some(cache), Some(replay)) = (&cache, replay)
        && let Some(entry) = connector.replayable(cache).await
    {
        let replayed = replay.reservation();
        let recording = entry.recording;
        let mounted = recording.mounted_digest(connector.server.updates.is_some());
        match mcp::catalog(
            connector.server.label(),
            &mcp::Source::replay(recording),
            &connector.server.resources,
            &connector.server.tool_filter,
            tools,
            replay,
        )
        .await
        {
            Ok(tree) => {
                if let Some(updates) = &connector.server.updates {
                    // A replay may only supply the initial binding.
                    let _ = updates.credential.set(entry.credential);
                }
                let revalidation = revalidation_for(&connector, template, tools, Some(mounted));
                return Ok(Prepared::Ready(Started {
                    tree,
                    name,
                    supervisor: supervise(Arc::clone(&connector), Ok(None), revalidation),
                    retry: None,
                }));
            }
            Err(replay_error) => {
                replayed.release();
                report(format_args!(
                    "catalog cache: could not replay the recording for {label}: {replay_error:#}"
                ));
            }
        }
    }
    Ok(Prepared::Cold(Cold {
        connector,
        paths,
        template,
    }))
}

// The directory starts empty. Lazy discovery stays cold until a catalog read.
fn pending_server(cold: Cold, tools: &ToolForm) -> Result<Started> {
    let Cold {
        connector,
        paths,
        template,
    } = cold;
    let tree = tree::Tree::empty(paths.bytes.clone(), paths.naming())?;
    let revalidation = revalidation_for(&connector, template, tools, None);
    let supervisor = supervise(Arc::clone(&connector), Ok(None), revalidation.clone());
    let (access, completion) = if connector.server.lazy_start {
        let (access, completion) = Access::deferred();
        (access, Some(completion))
    } else {
        supervisor.begin_retry();
        (Access::default(), None)
    };
    Ok(Started {
        tree,
        name: connector.server.name.clone(),
        supervisor,
        retry: Some(Retry {
            connector,
            paths: paths.for_replay(),
            revalidation,
            access: Arc::new(access),
            completion,
            first: AtomicBool::new(true),
        }),
    })
}

async fn discover_server(
    cold: Cold,
    cancelled: &mut watch::Receiver<()>,
    tools: &ToolForm,
) -> Result<Started> {
    let Cold {
        connector,
        paths,
        template,
    } = cold;
    let _slot = connector.discovery_slot(None, None).await;
    let bytes = paths.bytes.clone();
    let naming = paths.naming();
    let name = connector.server.name.clone();
    let cache = connector.cache.clone();
    let label = connector.label();
    let live = paths.reservation();
    let retry_paths = (naming == NamingPolicy::Posix).then(|| paths.for_replay());
    let ledger = connector.ledger();
    let discovered = connect_server(&connector, cancelled, tools, paths, ledger.clone()).await;
    let (tree, initial, mounted) = match discovered {
        Ok((tree, connected, recording)) => {
            if let Some(updates) = &connector.server.updates {
                updates.pin_discovery(ledger.as_deref());
            }
            let stored = cache
                .as_ref()
                .is_some_and(|cache| settle(cache, &label, ledger.as_deref(), Some(&recording)));
            let mounted = recording.mounted_digest(connector.server.updates.is_some());
            // The stored catalog is what a restart revalidates against, as after a cached mount.
            let release = stored
                && connector.server.releases_after_discovery()
                && connected.guard.held().is_none();
            let live = if release {
                if let Err(error) = connected.session.cancel().await {
                    report(format_args!("closing {label}: {error:#}"));
                }
                None
            } else {
                Some(Live::new(&connector, connected, None, ledger))
            };
            (tree, Ok(live), Some(mounted))
        }
        Err(error) => {
            if let Some(cache) = &cache {
                settle(cache, &label, ledger.as_deref(), None);
            }
            let text = redact_endpoint(format!("{error:#}"), &connector.server.uri);
            if error.downcast_ref::<StartupCancelled>().is_none() {
                report(format_args!("{text}"));
            }
            live.release();
            (tree::Tree::empty(bytes, naming)?, Err(text), None)
        }
    };
    let revalidation = revalidation_for(&connector, template, tools, mounted);
    let retry = retry_paths.filter(|_| initial.is_err()).map(|paths| Retry {
        connector: Arc::clone(&connector),
        paths,
        revalidation: revalidation.clone(),
        access: Arc::default(),
        completion: None,
        first: AtomicBool::new(false),
    });
    Ok(Started {
        tree,
        name,
        supervisor: supervise(connector, initial, revalidation),
        retry,
    })
}

// What a catalog fetched through `ledger` may be stored under: `Some(Some(digest))` for the one
// bearer token every request carried, `Some(None)` for a server that sends none, and `None` for
// nothing. A request the server refused with 401 or 403 drops the entry, whether or not the
// fetch went on to succeed, and a fetch that used more than one token stores nothing.
fn bind(
    cache: &Cache,
    label: &str,
    ledger: Option<&credential::Ledger>,
    fetched: bool,
) -> Option<Option<catalog_cache::Digest>> {
    match ledger.map(credential::Ledger::outcome) {
        None => Some(None),
        Some(credential::Outcome::Bound(digest)) => Some(Some(digest)),
        Some(credential::Outcome::Refused) => {
            report(format_args!(
                "catalog cache: {label} refused its credential, dropping its cached catalog"
            ));
            if let Err(error) = catalog_cache::remove(&cache.dir, &cache.key) {
                report(format_args!("catalog cache: {error:#}"));
            }
            None
        }
        Some(credential::Outcome::Unbound) => {
            if fetched {
                report(format_args!(
                    "catalog cache: not storing the catalog of {label}: its requests did not all carry one bearer token"
                ));
            }
            None
        }
    }
}

// Bring the cache entry in line with a discovery: a finished `recording` is stored under the
// credential `bind` allows.
fn settle(
    cache: &Cache,
    label: &str,
    ledger: Option<&credential::Ledger>,
    recording: Option<&mcp::Recording>,
) -> bool {
    let Some(credential) = bind(cache, label, ledger, recording.is_some()) else {
        return false;
    };
    let Some(recording) = recording else {
        return false;
    };
    if let Err(error) = catalog_cache::store(&cache.dir, &cache.key, credential, recording) {
        report(format_args!(
            "catalog cache: could not store the recording for {label}: {error:#}"
        ));
        return false;
    }
    true
}

/// What the background retry of a failed server's discovery needs. The paths collector is a
/// template: each attempt takes a fresh one that draws on the mount's shared budgets.
pub(crate) struct Retry {
    connector: Arc<Connector>,
    paths: tree::Paths,
    revalidation: Option<Arc<Revalidation>>,
    pub(crate) access: Arc<Access>,
    completion: Option<watch::Sender<()>>,
    // Set for a server the mount published while its first discovery was still to run, until
    // that discovery begins.
    first: AtomicBool,
}

impl Retry {
    pub(crate) fn is_first(&self) -> bool {
        self.first.load(Ordering::Relaxed)
    }
}

// The first discovery of a published server that fails gives up its place among the mount's
// initial outcomes. The retries after it are ordinary recovery.
fn discovery_failed(
    first: bool,
    server: usize,
    vfs: Option<&Vfs>,
    tools: &ToolForm,
    detail: String,
) -> Attempt {
    if first {
        report(format_args!("{detail}"));
        if let Some(vfs) = vfs {
            vfs.resolve_initial(server, tools);
        }
    }
    Attempt::Failed(detail)
}

// A successful attempt installs the catalog it found and hands the connected session to the
// supervisor, so the server is ready without a second connection. Only discovery runs again;
// no tool call is ever sent twice. As in a revalidation, a server that sends a bearer token
// has the cache entry bound to the token its requests carried: a refused request drops the
// entry, and a discovery that used more than one token stores nothing.
async fn rediscover(
    retry: &Retry,
    server: usize,
    vfs: &Weak<Vfs>,
    tools: &ToolForm,
    cancelled: &mut watch::Receiver<()>,
    reserved: Option<OwnedSemaphorePermit>,
) -> Attempt {
    let first = retry.first.swap(false, Ordering::Relaxed);
    let connector = &retry.connector;
    let (_slot, requested) = tokio::select! {
        biased;
        _ = cancelled.changed() => return Attempt::Cancelled,
        acquired = connector.discovery_slot(first.then_some(&retry.access), reserved) => acquired,
    };
    let label = connector.label();
    let paths = retry.paths.for_replay();
    let charges = paths.bytes.clone();
    let reservation = paths.reservation();
    let ledger = connector.ledger();
    let discovered = connect_server(connector, cancelled, tools, paths, ledger.clone()).await;
    let (tree, connected, recording) = match discovered {
        Ok(found) => found,
        Err(error) => {
            reservation.release();
            if let Some(cache) = &connector.cache {
                settle(cache, &label, ledger.as_deref(), None);
            }
            if error.downcast_ref::<StartupCancelled>().is_some() {
                return Attempt::Cancelled;
            }
            let detail = if connector.server.lazy_start
                && let Some(message) = connector.refused_message(&error)
            {
                message
            } else {
                redact_endpoint(format!("{error:#}"), &connector.server.uri)
            };
            return discovery_failed(first, server, vfs.upgrade().as_deref(), tools, detail);
        }
    };
    let credential = connector
        .cache
        .as_ref()
        .and_then(|cache| bind(cache, &label, ledger.as_deref(), true));
    let live = Live::new(connector, connected, None, ledger);
    let Some(vfs) = vfs.upgrade() else {
        reservation.release();
        stop_link(&live).await;
        return Attempt::Cancelled;
    };
    match vfs.install(server, tree, tools, Arc::clone(&live)) {
        Ok(()) => {
            if let Some(revalidation) = &retry.revalidation {
                if first {
                    let _ = revalidation
                        .initial_cost
                        .set((charges.charged(), reservation.nodes()));
                }
                *revalidation.mounted.lock().unwrap() =
                    Some(recording.mounted_digest(connector.server.updates.is_some()));
                // Shutdown waits for this attempt, so nothing stops the write part-way.
                if let Some(credential) = credential {
                    match revalidation
                        .publish(credential, recording, &Arc::default())
                        .await
                    {
                        Ok(()) if connector.server.releases_after_discovery() => {
                            let supervisor = &vfs.supervisors[server];
                            if requested {
                                tokio::select! {
                                    _ = cancelled.changed() => return Attempt::Cancelled,
                                    _ = supervisor.wait_for_claim(&live) => {}
                                    _ = tokio::time::sleep(HANDOFF_BUDGET) => {}
                                }
                            }
                            supervisor.release_unused(&live).await;
                        }
                        Ok(()) => {}
                        Err(error) => report(format_args!(
                            "catalog cache: could not store the recording for {label}: {error:#}"
                        )),
                    }
                }
            }
            live.follow();
            if !first {
                report(format_args!("{label}: discovery succeeded after a retry"));
            }
            Attempt::Done
        }
        Err(Refusal::ShuttingDown(live)) => {
            reservation.release();
            stop_link(&live).await;
            Attempt::Cancelled
        }
        Err(Refusal::Graft(live, error)) => {
            reservation.release();
            stop_link(&live).await;
            let detail = format!("adding the catalog of {label}: {error:#}");
            discovery_failed(first, server, Some(&*vfs), tools, detail)
        }
    }
}

async fn stop_link(live: &Live) {
    if let Err(error) = live.stop().await {
        report(format_args!("{error}"));
    }
}

async fn connect_server(
    connector: &Connector,
    cancelled: &mut watch::Receiver<()>,
    tools: &ToolForm,
    paths: tree::Paths,
    ledger: Option<Arc<credential::Ledger>>,
) -> Result<(tree::Tree, mcp::Connected, mcp::Recording)> {
    let label = connector.label();
    let server = &connector.server;
    let mcp::Connected {
        session: service,
        guard,
        expired,
    } = tokio::select! {
        biased;
        _ = cancelled.changed() => Err(StartupCancelled.into()),
        result = connector.open(ledger) => result,
    }?;
    let source = mcp::Source::live(service.peer().clone())
        .with_context(|| format!("connecting to {label}"))?;
    let discover = async {
        tokio::time::timeout(
            mcp::TIMEOUT,
            mcp::catalog(
                server.label(),
                &source,
                &server.resources,
                &server.tool_filter,
                tools,
                paths,
            ),
        )
        .await?
    };
    let tree = tokio::select! {
        biased;
        _ = cancelled.changed() => Err(StartupCancelled.into()),
        result = discover => result.with_context(|| format!("discovering {label}")),
    };
    match tree {
        Ok(tree) => {
            let connected = mcp::Connected {
                session: service,
                guard,
                expired,
            };
            Ok((tree, connected, source.into_recording()))
        }
        Err(error) => {
            if let Err(close) = service.cancel().await {
                report(format_args!("closing {label}: {close:#}"));
            }
            Err(error)
        }
    }
}

/// Keeps the supervisors of a mounted VFS: each one starts its MCP server on first use and
/// stops it at shutdown. It also runs the background retries of the servers that failed at
/// mount.
pub struct Sessions {
    mount: Arc<std::sync::OnceLock<Weak<Vfs>>>,
    pub(crate) supervisors: Vec<Arc<Supervisor<Live>>>,
    cancel: watch::Sender<()>,
    retries: JoinSet<()>,
}

impl Sessions {
    fn new(
        supervisors: Vec<Arc<Supervisor<Live>>>,
        mount: Arc<std::sync::OnceLock<Weak<Vfs>>>,
    ) -> Self {
        Self {
            supervisors,
            mount,
            cancel: watch::channel(()).0,
            retries: JoinSet::new(),
        }
    }

    /// Retry each failed server's discovery in the background until it succeeds or the mount
    /// shuts down. Dropping the sessions ends the retries too.
    pub(crate) fn retry(&mut self, vfs: &Arc<Vfs>, tools: &ToolForm, retries: Vec<Option<Retry>>) {
        self.mount
            .set(Arc::downgrade(vfs))
            .expect("a session belongs to one mount");
        for (server, retry) in retries.into_iter().enumerate() {
            if let Some(live) = self.supervisors[server].link() {
                live.follow();
            }
            let Some(mut retry) = retry else { continue };
            let completion = retry.completion.take();
            let supervisor = Arc::clone(&self.supervisors[server]);
            let vfs = Arc::downgrade(vfs);
            let tools = tools.clone();
            let cancelled = self.cancel.subscribe();
            let retry = Arc::new(retry);
            let access = Arc::clone(&retry.access);
            let first = retry.is_first();
            let mut reserved = first.then(|| retry.connector.reserve_slot()).flatten();
            let attempt = {
                let cancelled = cancelled.clone();
                move || -> BoxFuture<'static, Attempt> {
                    let retry = Arc::clone(&retry);
                    let vfs = vfs.clone();
                    let tools = tools.clone();
                    let mut cancelled = cancelled.clone();
                    let reserved = reserved.take();
                    Box::pin(async move {
                        rediscover(&retry, server, &vfs, &tools, &mut cancelled, reserved).await
                    })
                }
            };
            recovery::spawn(
                &mut self.retries,
                supervisor,
                access,
                cancelled,
                first,
                completion,
                attempt,
            );
        }
    }

    pub async fn shutdown(mut self) -> Result<()> {
        if let Some(mount) = self.mount.get().and_then(Weak::upgrade) {
            mount.publishing.lock().unwrap().closed = true;
        }
        self.cancel.send_replace(());
        let mut stopped = Ok(());
        while let Some(result) = self.retries.join_next().await {
            stopped = stopped.and(result.map_err(anyhow::Error::from));
        }
        stopped.and(stop_servers(self.supervisors).await)
    }
}

async fn stop_servers(servers: Vec<Arc<Supervisor<Live>>>) -> Result<()> {
    let mut pending = JoinSet::new();
    for server in servers {
        pending.spawn(async move { server.shutdown().await });
    }
    let mut stopped = Ok(());
    while let Some(result) = pending.join_next().await {
        let outcome = match result {
            Ok(stop) => stop.map_err(anyhow::Error::msg),
            Err(error) => Err(error.into()),
        };
        stopped = stopped.and(outcome);
    }
    stopped.context("closing MCP sessions")
}

/// The catalog, sessions and names of a started mount, with the servers that failed to start.
pub(crate) struct Mounted {
    pub(crate) tree: tree::Tree,
    pub(crate) sessions: Sessions,
    pub(crate) names: Vec<Option<String>>,
    pub(crate) retries: Vec<Option<Retry>>,
}

pub(crate) async fn start_servers(
    mut servers: Vec<Server>,
    naming: NamingPolicy,
    tools: ToolForm,
    stop: impl Future<Output = ()>,
    mode: crate::ScriptMode,
    early: bool,
) -> Result<Option<Mounted>> {
    ensure!(!servers.is_empty(), "at least one MCP server is required");
    ensure!(
        servers.len() == 1 || servers.iter().all(|server| server.name.is_some()),
        "multiple MCP servers require names"
    );
    let progressive = Server::any_progressive_start(&servers);
    let lazy = servers[0].lazy_start;
    let named_mount = servers[0].name.is_some();
    ensure!(
        !progressive || (early && servers.len() > 1),
        "{PROGRESSIVE_FLAG} requires macOS startup with recovery"
    );
    let names = servers.iter().filter_map(|server| server.name.as_deref());
    let mut paths = tree::Paths::for_mount_options(servers.len(), names, naming, &tools)?;
    for server in &mut paths {
        server.mode = mode;
    }
    let token_envs = token_environment(&servers);
    let (cancel, cancelled) = watch::channel(());
    let mut pending = JoinSet::new();
    let slots = servers
        .iter()
        .any(Server::releases_after_discovery)
        .then(|| Arc::new(DiscoverySlots::new(progressive)));
    for server in &mut servers {
        server.discovery_slots = slots.clone().filter(|_| server.releases_after_discovery());
    }
    let mount = Arc::new(std::sync::OnceLock::new());
    let refresh_slots = Arc::new(Semaphore::new(RELEASING_DISCOVERIES));
    for (index, (mut server, paths)) in servers.into_iter().zip(paths).enumerate() {
        let live_tools = naming == NamingPolicy::Posix;
        #[cfg(target_os = "macos")]
        let live_tools = live_tools && mode != crate::ScriptMode::Shared;
        if live_tools {
            server.updates = Some(Arc::new(ToolUpdates {
                mount: Arc::clone(&mount),
                credential: Default::default(),
                untracked: AtomicBool::new(false),
                refresh: Default::default(),
                sequence: AtomicU64::new(0),
                slots: Arc::clone(&refresh_slots),
                server: index,
                paths: paths.for_replay(),
                form: tools.clone(),
                filter: server.tool_filter.clone(),
            }));
        }
        let token_envs = token_envs.clone();
        let cancelled = cancelled.clone();
        let tools = tools.clone();
        pending.spawn(async move {
            let prepared = if early || lazy {
                prepare_server(server, token_envs, &tools, paths).await
            } else {
                start_server(server, token_envs, cancelled, &tools, paths)
                    .await
                    .map(Prepared::Ready)
            };
            (index, prepared)
        });
    }
    let mut started = Vec::new();
    let mut cold = Vec::new();
    let mut failure = None;
    let mut stop_requested = false;
    tokio::pin!(stop);
    loop {
        loop {
            let result = tokio::select! {
                biased;
                _ = &mut stop, if !stop_requested => {
                    stop_requested = true;
                    cancel.send_replace(());
                    continue;
                }
                result = pending.join_next() => result,
            };
            let Some(result) = result else { break };
            let error = match result {
                Ok((index, Ok(Prepared::Ready(server)))) => {
                    started.push((index, server));
                    continue;
                }
                Ok((index, Ok(Prepared::Cold(server)))) => {
                    cold.push((index, server));
                    continue;
                }
                Ok((_, Err(error))) => error,
                Err(error) => error.into(),
            };
            if failure.is_none() {
                failure = Some(error);
                cancel.send_replace(());
            }
        }
        // For a progressive mount the server directories and status are useful even
        // before the first catalog arrives. Otherwise keep the cold startup barrier.
        if stop_requested
            || failure.is_some()
            || cold.is_empty()
            || !started.is_empty()
            || progressive
            || lazy
        {
            break;
        }
        for (index, server) in cold.drain(..) {
            let (mut cancelled, tools) = (cancelled.clone(), tools.clone());
            pending.spawn(async move {
                let found = discover_server(server, &mut cancelled, &tools).await;
                (index, found.map(Prepared::Ready))
            });
        }
    }
    if stop_requested || failure.is_some() {
        let supervisors = started
            .into_iter()
            .map(|(_, server)| server.supervisor)
            .collect();
        let stopped = stop_servers(supervisors).await;
        if stop_requested {
            return stopped.map(|()| None);
        }
        return Err(failure.unwrap());
    }
    let qualified_only = !cold.is_empty() && named_mount;
    for (index, server) in cold {
        match pending_server(server, &tools) {
            Ok(server) => started.push((index, server)),
            Err(error) => {
                let supervisors = started.into_iter().map(|(_, s)| s.supervisor).collect();
                // The tree error is the one that surfaces; a failed stop adds nothing to it.
                let _ = stop_servers(supervisors).await;
                return Err(error);
            }
        }
    }
    // The merged tree records each backend by its position in the supervisors slice.
    started.sort_unstable_by_key(|(index, _)| *index);
    let mut catalogs = Vec::with_capacity(started.len());
    let mut supervisors = Vec::with_capacity(started.len());
    let mut names = Vec::with_capacity(started.len());
    let mut retries = Vec::with_capacity(started.len());
    for (_, server) in started {
        catalogs.push((server.name.clone(), server.tree));
        supervisors.push(server.supervisor);
        names.push(server.name);
        retries.push(server.retry);
    }
    let tree = if qualified_only {
        qualified(catalogs)
    } else {
        finalize(catalogs, &tools)
    };
    match tree {
        Ok(tree) => Ok(Some(Mounted {
            tree,
            sessions: Sessions::new(supervisors, mount),
            names,
            retries,
        })),
        Err(error) => {
            // The tree error is the one that surfaces; a failed stop adds nothing to it.
            let _ = stop_servers(supervisors).await;
            Err(error)
        }
    }
}

/// The steps that turn the servers' catalogs into the mounted namespace. A catalog that fails
/// them cannot be mounted.
fn finalize(
    mut catalogs: Vec<(Option<String>, tree::Tree)>,
    tools: &ToolForm,
) -> Result<tree::Tree> {
    let mut tree = if catalogs.len() == 1 && catalogs[0].0.is_none() {
        catalogs.pop().unwrap().1
    } else {
        tree::Tree::merge(named(catalogs))?
    };
    tree.add_status()?;
    tree.finish(tools)?;
    Ok(tree)
}

/// The namespace of a mount that publishes before every server has discovered its catalog:
/// each server's directory and `status`. The merged namespaces and `search` follow once every
/// server's first outcome is known.
fn qualified(catalogs: Vec<(Option<String>, tree::Tree)>) -> Result<tree::Tree> {
    let mut tree = tree::Tree::import(named(catalogs))?;
    tree.add_status()?;
    Ok(tree)
}

fn named(catalogs: Vec<(Option<String>, tree::Tree)>) -> Vec<(String, tree::Tree)> {
    catalogs
        .into_iter()
        .map(|(name, tree)| (name.expect("server names in a named mount"), tree))
        .collect()
}

/// Drop userinfo, query and fragment from every copy of the server URL in an error text: the
/// text is printed and served in the `status` file, and a URL can carry a credential.
fn redact_endpoint(error: String, uri: &str) -> String {
    let Ok(mut url) = url::Url::parse(uri) else {
        return error;
    };
    // The HTTP client prints the URL without its userinfo, and may drop the fragment.
    let mut forms = vec![uri.to_owned(), url.to_string()];
    let mut stripped = url.clone();
    stripped.set_fragment(None);
    forms.push(stripped.to_string());
    // Setting userinfo fails only on a URL that cannot carry it, which has none to drop.
    if url.set_username("").is_err() || url.set_password(None).is_err() {
        return error;
    }
    forms.push(url.to_string());
    url.set_fragment(None);
    forms.push(url.to_string());
    url.set_query(None);
    forms
        .into_iter()
        .fold(error, |error, form| error.replace(&form, url.as_str()))
}

/// The `status` file: one tab-separated line per server, `name state since detail`.
pub(crate) fn render_status<'a>(
    servers: impl IntoIterator<Item = (Option<&'a str>, Snapshot)>,
) -> Vec<u8> {
    let mut out = String::new();
    for (name, snapshot) in servers {
        let (state, detail) = match (snapshot.phase, snapshot.failure) {
            (Phase::Running, _) => {
                let hold = snapshot.hold.map(|hold| format!("idle-blocked: {hold}"));
                let notes: Vec<_> = snapshot.note.into_iter().chain(hold).collect();
                ("ready", notes.join("; "))
            }
            (Phase::Starting, _) => ("starting", String::new()),
            (Phase::Stopping, _) => ("stopping", String::new()),
            (Phase::Stopped, Some(detail)) => (
                "failed",
                match snapshot.retry {
                    Some(retry) => format!("{detail} (next retry {})", rfc3339(retry)),
                    None => detail,
                },
            ),
            (Phase::Stopped, None) => ("cold", snapshot.note.unwrap_or_default()),
        };
        let detail = detail.replace(['\t', '\n'], " ");
        out.push_str(&format!(
            "{}\t{state}\t{}\t{detail}\n",
            name.unwrap_or("-").replace(['\t', '\n'], " "),
            rfc3339(snapshot.since),
        ));
    }
    out.into_bytes()
}

fn rfc3339(time: SystemTime) -> String {
    let seconds = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_explicit_lookup_can_pass_a_full_background_queue() {
        let slots = DiscoverySlots::new(true);
        let limit = slots.background.available_permits();
        assert!((2..RELEASING_DISCOVERIES).contains(&limit));
        let background = slots
            .background
            .clone()
            .acquire_many_owned(limit as u32)
            .await
            .unwrap();
        let demand = Access::default();
        demand.request_tools();
        let (permit, requested) =
            tokio::time::timeout(HANDOFF_BUDGET, slots.acquire(Some(&demand)))
                .await
                .unwrap();
        assert!(requested);
        assert_eq!(slots.requested.as_ref().unwrap().available_permits(), 0);
        drop((permit, background));
        let start = tokio::time::Instant::now();
        let (_, requested) = slots.acquire(Some(&Access::default())).await;
        assert!(!requested);
        assert_eq!(start.elapsed(), HANDOFF_BUDGET);
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_cohort_holds_the_background_slots_in_server_order() {
        let slots = DiscoverySlots::new(true);
        let limit = slots.background.available_permits();
        let mut reserved: Vec<_> = (0..limit).map(|_| slots.reserve()).collect();
        assert!(reserved.iter().all(Option::is_some));
        assert!(slots.reserve().is_none());
        assert_eq!(slots.background.available_permits(), 0);

        // A later server queues for a background slot until a reserved one finishes.
        let later = Access::default();
        assert!(
            tokio::time::timeout(HANDOFF_BUDGET * 4, slots.acquire(Some(&later)))
                .await
                .is_err()
        );

        // A reserved server with no explicit lookup waits out the budget, then runs on its slot.
        let start = tokio::time::Instant::now();
        let (permit, requested) =
            DiscoverySlots::hold(reserved.remove(0).unwrap(), &Access::default()).await;
        assert!(!requested);
        assert_eq!(start.elapsed(), HANDOFF_BUDGET);

        // An explicit lookup starts it at once, on the same slot and not the priority one.
        let demand = Access::default();
        demand.request_tools();
        let start = tokio::time::Instant::now();
        let (urgent, requested) = DiscoverySlots::hold(reserved.remove(0).unwrap(), &demand).await;
        assert!(requested);
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(slots.requested.as_ref().unwrap().available_permits(), 1);
        assert_eq!(slots.background.available_permits(), 0);

        drop((permit, urgent));
        assert_eq!(slots.background.available_permits(), 2);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn local_discovery_replays_both_pages_without_starting_the_backend() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let args = [
            OsString::from("/usr/bin/env"),
            OsString::from("python3"),
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../tests/mcp_server.py")
                .into_os_string(),
            OsString::from("--tools-only"),
            OsString::from("--writable-lookup"),
            dir.path().join("changed").into_os_string(),
            OsString::from("--call-log"),
            dir.path().join("calls").into_os_string(),
        ];
        let open = || local::LocalServer::new("books", &args, Duration::from_secs(60), dir.path());
        let direct = json!({"name":"lookup","arguments":{"foo":3}});
        let cold = open().await.unwrap();
        for initialized in [false, true] {
            if initialized {
                cold.rpc("initialize", &json!({"protocolVersion":"2025-03-26"}))
                    .await
                    .unwrap()
                    .unwrap();
            }
            let error = cold.rpc("tools/call", &direct).await.unwrap().unwrap_err();
            assert_eq!(error["code"], -32602);
            if !initialized {
                assert_eq!(cold.phase(), Phase::Stopped);
            }
        }
        cold.shutdown().await.unwrap();
        let cold = open().await.unwrap();
        let error = cold.rpc("tools/call", &direct).await.unwrap().unwrap_err();
        assert_eq!(error["code"], -32602);
        assert_eq!(cold.phase(), Phase::Stopped);
        assert!(!dir.path().join("calls").exists());
        cold.shutdown().await.unwrap();

        let server = open().await.unwrap();
        let first = server.rpc("tools/list", &json!({})).await.unwrap().unwrap();
        assert_eq!(first["tools"].as_array().unwrap().len(), 6);
        server.shutdown().await.unwrap();

        let server = open().await.unwrap();
        let tools = server.rpc("tools/list", &json!({})).await.unwrap().unwrap();
        assert_eq!(tools, first);
        assert_eq!(server.phase(), Phase::Stopped);
        std::fs::write(dir.path().join("changed"), "").unwrap();
        assert_eq!(
            server
                .rpc("initialize", &json!({}))
                .await
                .unwrap()
                .unwrap_err()["code"],
            -32602
        );
        assert_eq!(server.phase(), Phase::Stopped);
        server
            .rpc(
                "tools/call",
                &json!({"name":"do_stuff","arguments":{"foo":1}}),
            )
            .await
            .unwrap()
            .unwrap();
        let args = json!({"name":"lookup","arguments":{"foo": 3}});
        for _ in 0..2 {
            let error = server.rpc("tools/call", &args).await.unwrap().unwrap_err();
            assert_eq!(error["code"], -32602);
            let init = server
                .rpc("initialize", &json!({"protocolVersion":"2025-03-26"}))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(init["protocolVersion"], "2025-03-26");
        }
        // A restart before tools/list still has the old published definition on disk.
        server.shutdown().await.unwrap();
        let server = open().await.unwrap();
        let error = server.rpc("tools/call", &args).await.unwrap().unwrap_err();
        assert_eq!(error["code"], -32602);
        let updated = server.rpc("tools/list", &json!({})).await.unwrap().unwrap();
        assert_ne!(updated, first);
        server.shutdown().await.unwrap();
        // A published snapshot is sufficient even without a list call on this listener.
        let server = open().await.unwrap();
        assert_eq!(server.phase(), Phase::Stopped);
        let reply = server.rpc("tools/call", &args).await.unwrap().unwrap();
        assert_eq!(reply["structuredContent"]["foo"], 3);
        assert_eq!(server.phase(), Phase::Running);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("calls")).unwrap(),
            "do_stuff\nlookup\n"
        );
        std::fs::remove_file(dir.path().join("changed")).unwrap();
        let error = server.rpc("tools/call", &args).await.unwrap().unwrap_err();
        assert_eq!(
            error["message"],
            "Tool definition changed. Refresh tools/list."
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("calls")).unwrap(),
            "do_stuff\nlookup\n"
        );
        assert_eq!(
            server.rpc("tools/list", &json!({})).await.unwrap().unwrap(),
            first
        );
        let reply = server.rpc("tools/call", &args).await.unwrap().unwrap();
        assert_eq!(reply["structuredContent"]["foo"], 3);
        server.shutdown().await.unwrap();
    }

    #[test]
    fn an_endpoint_credential_never_reaches_a_startup_error() {
        let uri = "https://user:hunter2@example.invalid/mcp?key=sekret#frag";
        let error = format!("error sending request for url ({uri}): refused, retry {uri}");
        let shown = redact_endpoint(error.clone(), uri);
        assert_eq!(
            shown,
            "error sending request for url (https://example.invalid/mcp): refused, retry https://example.invalid/mcp"
        );
        let sent =
            "send failed for url (https://example.invalid/mcp?key=sekret): refused".to_owned();
        assert_eq!(
            redact_endpoint(sent, uri),
            "send failed for url (https://example.invalid/mcp): refused"
        );
        assert_eq!(
            redact_endpoint(error, "not a url"),
            format!("error sending request for url ({uri}): refused, retry {uri}")
        );
    }

    #[test]
    fn a_status_row_keeps_one_line_and_four_columns() {
        let snapshot = Snapshot {
            phase: Phase::Stopped,
            since: SystemTime::UNIX_EPOCH,
            failure: Some("x\ty\nz".into()),
            note: None,
            retry: None,
            hold: None,
        };
        assert_eq!(
            String::from_utf8(render_status([(Some("a\tb\nc"), snapshot)])).unwrap(),
            "a b c\tfailed\t1970-01-01T00:00:00Z\tx y z\n"
        );
    }

    #[test]
    fn an_unsupported_scheme_is_rejected_at_parse() {
        let args = ["/mount", "--server", "invalid", "bad://unsupported"].map(OsString::from);
        let error = parse_mount(&args)
            .err()
            .expect("a bad scheme must not parse");
        assert_eq!(
            error.to_string(),
            "expected an http(s) endpoint or stdio://"
        );
    }

    #[test]
    fn mount_options_are_scoped_to_their_server() {
        let args = [
            "/mount",
            "--server",
            "local",
            "stdio://",
            "--resource",
            "file://a",
            "--command",
            "fixture",
            "--flag",
            "literal",
            "--server",
            "tools",
            "https://example.com/mcp",
            "--bearer-token-env",
            "MCP_REMOTE_TOKEN",
            "--resource",
            "file://b",
        ]
        .map(OsString::from);
        let (mountpoint, servers, _, _) = parse_mount(&args).unwrap();
        assert_eq!(mountpoint, Path::new("/mount"));
        let [local, remote] = servers.as_slice() else {
            panic!("expected two servers");
        };
        assert_eq!(local.name.as_deref(), Some("local"));
        assert_eq!(local.uri, "stdio://");
        assert_eq!(local.resources, ["file://a"]);
        assert_eq!(local.command, ["fixture", "--flag", "literal"]);
        assert_eq!(remote.name.as_deref(), Some("tools"));
        assert_eq!(remote.uri, "https://example.com/mcp");
        assert_eq!(remote.resources, ["file://b"]);
        assert_eq!(remote.token_env.as_deref(), Some("MCP_REMOTE_TOKEN"));
        assert!(remote.command.is_empty());
    }

    #[test]
    fn single_http_server_accepts_repeated_tool_patterns() {
        let args = [
            "https://example.test/mcp",
            "/mount",
            "--allow-tool",
            "list_*",
            "--deny-tool",
            "*_private",
            "--allow-tool",
            "get_*",
            "--deny-tool",
            "bad/?",
            "--read-only-tools",
        ]
        .map(OsString::from);
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let filter = &servers[0].tool_filter;
        assert_eq!(filter.allow, ["list_*", "get_*"]);
        assert_eq!(filter.deny, ["*_private", "bad/?"]);
        assert!(filter.read_only);
    }

    #[test]
    fn single_stdio_server_keeps_filter_flags_after_command_separator() {
        let command = ["fixture", "--allow-tool", "literal", "--read-only-tools"];
        let args = ["stdio://", "/mount", "--deny-tool", "write_*", "--"]
            .into_iter()
            .chain(command)
            .map(OsString::from)
            .collect::<Vec<_>>();
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let server = &servers[0];
        assert_eq!(server.tool_filter.deny, ["write_*"]);
        assert!(server.tool_filter.allow.is_empty());
        assert!(!server.tool_filter.read_only);
        assert_eq!(server.command, command);
    }

    #[test]
    fn named_servers_use_their_own_tool_filters() {
        let args = [
            "/mount",
            "--server",
            "local",
            "stdio://",
            "--allow-tool",
            "get_*",
            "--command",
            "fixture",
            "--deny-tool",
            "literal",
            "--read-only-tools",
            "--server",
            "remote",
            "https://example.test/mcp",
            "--read-only-tools",
            "--deny-tool",
            "list_*",
        ]
        .map(OsString::from);
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let [local, remote] = servers.as_slice() else {
            panic!("expected two servers");
        };
        assert_eq!(local.tool_filter.allow, ["get_*"]);
        assert!(local.tool_filter.deny.is_empty());
        assert!(!local.tool_filter.read_only);
        assert_eq!(
            local.command,
            ["fixture", "--deny-tool", "literal", "--read-only-tools"]
        );
        assert!(remote.tool_filter.allow.is_empty());
        assert_eq!(remote.tool_filter.deny, ["list_*"]);
        assert!(remote.tool_filter.read_only);
    }

    #[test]
    fn tool_filters_reject_missing_and_empty_patterns_and_duplicate_read_only() {
        let base = ["https://example.test/mcp", "/mount"].map(OsString::from);
        for flag in ["--allow-tool", "--deny-tool"] {
            for value in [None, Some(OsString::new())] {
                let args: Vec<_> = base
                    .clone()
                    .into_iter()
                    .chain([flag.into()])
                    .chain(value)
                    .collect();
                assert_eq!(
                    parse_mount(&args).err().unwrap().to_string(),
                    format!("{flag} requires a pattern")
                );
            }
        }
        let args = base
            .into_iter()
            .chain(["--read-only-tools".into(), "--read-only-tools".into()])
            .collect::<Vec<_>>();
        assert_eq!(
            parse_mount(&args).err().unwrap().to_string(),
            "duplicate --read-only-tools"
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn tool_filter_patterns_require_utf8() {
        #[cfg(unix)]
        let invalid = std::os::unix::ffi::OsStringExt::from_vec(vec![0xff]);
        #[cfg(windows)]
        let invalid = std::os::windows::ffi::OsStringExt::from_wide(&[0xd800]);
        let args = [
            "https://example.test/mcp".into(),
            "/mount".into(),
            "--allow-tool".into(),
            invalid,
        ];
        assert_eq!(
            parse_mount(&args).err().unwrap().to_string(),
            "--allow-tool requires a pattern"
        );
    }

    #[test]
    fn credential_command_is_per_http_server_and_excludes_static_tokens() {
        let args = [
            "/mount",
            "--server",
            "a",
            "https://example.test/a",
            "--bearer-token-command",
            "/helper with spaces",
            "--server",
            "b",
            "https://example.test/b",
            "--bearer-token-env",
            "MCP_TEST_TOKEN",
        ]
        .map(OsString::from);
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        assert_eq!(
            servers[0].token_command.as_deref(),
            Some(Path::new("/helper with spaces"))
        );
        assert!(servers[0].bearer_token().unwrap().is_none());
        assert!(servers[1].token_command.is_none());
        let legacy = [
            "https://example.test",
            "/mount",
            "--bearer-token-command",
            "/helper",
        ]
        .map(OsString::from);
        assert!(parse_mount(&legacy).unwrap().1[0].token_command.is_some());
        for args in [
            &["stdio://", "/mount", "--bearer-token-command", "/helper"][..],
            &["https://example.test", "/mount", "--bearer-token-command"],
            &[
                "/mount",
                "--server",
                "a",
                "https://example.test",
                "--bearer-token-env",
                "MCP_TEST_TOKEN",
                "--bearer-token-command",
                "/helper",
            ],
        ] {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            assert!(parse_mount(&args).is_err());
        }
    }

    #[test]
    fn legacy_mount_options_keep_the_single_server_layout() {
        let args = [
            "stdio://",
            "/mount",
            "--resource",
            "file://a",
            "--",
            "fixture",
        ]
        .map(OsString::from);
        let (mountpoint, servers, _, _) = parse_mount(&args).unwrap();
        assert_eq!(mountpoint, Path::new("/mount"));
        assert_eq!(servers[0].name, None);
        assert_eq!(servers[0].resources, ["file://a"]);
        assert_eq!(servers[0].command, ["fixture"]);
    }

    #[test]
    fn legacy_mount_rejects_missing_stdio_program() {
        for args in [&["stdio://", "/mount"][..], &["stdio://", "/mount", "--"]] {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            let error = parse_mount(&args).err().unwrap();
            assert_eq!(error.to_string(), "stdio:// requires -- PROGRAM [ARGS...]");
        }
    }

    #[test]
    fn legacy_mount_rejects_program_for_http() {
        let args = ["https://example.com/mcp", "/mount", "--", "fixture"].map(OsString::from);
        let error = parse_mount(&args).err().unwrap();
        assert_eq!(error.to_string(), "-- is only valid for stdio://");
    }

    #[test]
    fn leading_policy_can_be_combined_with_timeout_in_either_order() {
        let timeout = ["--request-timeout", "0.5"];
        let policy = ["--policy-command", "/path with spaces/check"];
        for leading in [[policy, timeout], [timeout, policy]] {
            let args: Vec<_> = leading
                .into_iter()
                .flatten()
                .chain(["/mnt", "--server", "a", "https://example.test"])
                .map(OsString::from)
                .collect();
            let (mount, servers, timeout, _) = parse_mount(&args).unwrap();
            assert_eq!(mount, Path::new("/mnt"));
            assert_eq!(timeout, Duration::from_millis(500));
            assert_eq!(
                servers[0]
                    .policy_command
                    .as_ref()
                    .map(|(path, _)| path.as_path()),
                Some(Path::new(policy[1])),
            );
            assert_eq!(
                command_policy(&servers).unwrap().timeout(),
                Duration::from_secs(5)
            );
        }
        for invalid in [
            &["--policy-command"][..],
            &[
                "--policy-command",
                "a",
                "--policy-command",
                "b",
                "https://example.test",
                "/mnt",
            ],
        ] {
            let args: Vec<_> = invalid.iter().map(OsString::from).collect();
            assert!(parse_mount(&args).is_err());
        }
    }

    #[test]
    fn leading_policy_timeout_reaches_the_policy_in_both_mount_forms() {
        let policy = ["--policy-command", "check"];
        let request_timeout = ["--request-timeout", "0.5"];
        for (mount_args, seconds, expected) in [
            (
                &["https://example.test", "/mnt"][..],
                "30.25",
                Duration::from_millis(30_250),
            ),
            (
                &["/mnt", "--server", "a", "https://example.test"][..],
                "300",
                Duration::from_secs(300),
            ),
        ] {
            let policy_timeout = ["--policy-timeout", seconds];
            for leading in [
                [policy_timeout, policy, request_timeout],
                [policy_timeout, request_timeout, policy],
                [policy, policy_timeout, request_timeout],
                [policy, request_timeout, policy_timeout],
                [request_timeout, policy_timeout, policy],
                [request_timeout, policy, policy_timeout],
            ] {
                let args: Vec<_> = leading
                    .into_iter()
                    .flatten()
                    .chain(mount_args.iter().copied())
                    .map(OsString::from)
                    .collect();
                let (mount, servers, timeout, _) = parse_mount(&args).unwrap();
                assert_eq!(mount, Path::new("/mnt"));
                assert_eq!(timeout, Duration::from_millis(500));
                assert_eq!(command_policy(&servers).unwrap().timeout(), expected);
            }
        }
    }

    #[test]
    fn a_url_with_userinfo_keeps_no_catalog_cache() {
        // Mutation: drop the userinfo or query check in `Server::cache` -> this test fails.
        for (uri, cached) in [
            ("https://user:secret@example.test/mcp", false),
            ("https://user@example.test/mcp", false),
            ("https://example.test/mcp?key=secret", false),
            ("https://example.test/mcp", true),
        ] {
            let args = ["--cache-dir", "/tmp/oxmcp-cache", uri, "/mnt"];
            let (_, servers, _, _) = parse_mount(&args.map(OsString::from)).unwrap();
            assert_eq!(servers[0].cache(&Ok(None)).is_some(), cached, "{uri}");
        }
    }

    // Mutation: drop the `bearer && stdio` or the `token.is_err()` exclusion in `Server::cache`
    // -> that row goes RED.
    #[cfg(unix)]
    #[test]
    fn a_bearer_token_binds_an_http_cache_and_other_credentials_keep_none() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let token = || Ok(Some(Token::new("synthetic-token".into())));
        let server = |uri: &str, extra: &[&str]| {
            let mut args = vec!["--cache-dir", cache.to_str().unwrap(), uri, "/mnt"];
            args.extend_from_slice(extra);
            let args: Vec<_> = args.into_iter().map(OsString::from).collect();
            parse_mount(&args).unwrap().1.remove(0)
        };
        let http = server("https://example.test/mcp", &[]);
        assert!(http.cache(&Ok(None)).unwrap().credential.is_none());
        assert!(http.cache(&token()).unwrap().credential.is_some());
        assert!(http.cache(&Err(anyhow::anyhow!("unreadable"))).is_none());
        let file = server(
            "https://example.test/mcp",
            &["--bearer-token-file", "/run/token"],
        );
        assert!(file.cache(&Ok(None)).unwrap().credential.is_some());
        let userinfo = server("https://user:secret@example.test/mcp", &[]);
        assert!(userinfo.cache(&token()).is_none());
        let mut stdio = server("stdio://", &["--", "fixture"]);
        assert!(stdio.cache(&Ok(None)).is_some());
        stdio.token_env = Some("SYNTHETIC_TOKEN".into());
        assert!(stdio.cache(&Ok(None)).is_none());
        assert!(stdio.cache(&token()).is_none());
    }

    #[test]
    fn cache_dir_reaches_every_server_and_rejects_empty_and_duplicate_values() {
        let named = [
            "--cache-dir",
            "/tmp/oxmcp-cache",
            "/mnt",
            "--server",
            "a",
            "stdio://",
            "--command",
            "fixture",
            "--server",
            "b",
            "https://example.test",
        ];
        let (_, servers, _, _) = parse_mount(&named.map(OsString::from)).unwrap();
        assert_eq!(
            servers
                .iter()
                .map(|server| server.cache_dir.as_deref())
                .collect::<Vec<_>>(),
            vec![Some(Path::new("/tmp/oxmcp-cache")); 2]
        );
        assert!(!Server::any_progressive_start(&servers));
        let progressive = ["--progressive-start"]
            .into_iter()
            .chain(named)
            .map(OsString::from)
            .collect::<Vec<_>>();
        assert_eq!(parse_mountpoint(&progressive).unwrap(), Path::new("/mnt"));
        let (_, servers, _, _) = parse_mount(&progressive).unwrap();
        assert!(Server::any_progressive_start(&servers));
        let single = [
            "--cache-dir",
            "/tmp/oxmcp-cache",
            "stdio://",
            "/mnt",
            "--",
            "fixture",
        ];
        let (_, servers, _, _) = parse_mount(&single.map(OsString::from)).unwrap();
        assert_eq!(
            servers[0].cache_dir,
            Some(PathBuf::from("/tmp/oxmcp-cache"))
        );
        for (invalid, expected) in [
            (
                vec![
                    "--cache-dir",
                    "a",
                    "--cache-dir",
                    "b",
                    "https://example.test",
                    "/mnt",
                ],
                "duplicate --cache-dir",
            ),
            (
                vec!["--cache-dir", "", "https://example.test", "/mnt"],
                "--cache-dir requires a directory",
            ),
            (vec!["--cache-dir"], "--cache-dir requires a directory"),
        ] {
            let args: Vec<_> = invalid.iter().map(OsString::from).collect();
            assert_eq!(parse_mount(&args).err().unwrap().to_string(), expected);
        }
    }

    #[test]
    fn policy_timeout_rejects_missing_or_invalid_seconds() {
        for value in [
            None,
            Some("bad"),
            Some("0"),
            Some("-1"),
            Some("300.01"),
            Some("NaN"),
            Some("inf"),
        ] {
            let args: Vec<_> = ["--policy-command", "check", "--policy-timeout"]
                .into_iter()
                .chain(value)
                .map(OsString::from)
                .collect();
            assert_eq!(
                parse_mount(&args).err().unwrap().to_string(),
                "--policy-timeout requires positive seconds up to 300",
            );
        }
    }

    #[test]
    fn policy_timeout_requires_a_command_and_can_only_be_set_once() {
        for (leading, expected) in [
            (
                &["--policy-timeout", "10"][..],
                "--policy-timeout requires --policy-command",
            ),
            (
                &[
                    "--policy-timeout",
                    "10",
                    "--policy-command",
                    "check",
                    "--policy-timeout",
                    "20",
                ][..],
                "duplicate --policy-timeout",
            ),
        ] {
            let args: Vec<_> = leading
                .iter()
                .copied()
                .chain(["https://example.test", "/mnt"])
                .map(OsString::from)
                .collect();
            assert_eq!(parse_mount(&args).err().unwrap().to_string(), expected);
        }
    }

    #[test]
    fn legacy_mountpoint_can_spell_request_timeout() {
        for args in [
            &[
                "stdio://",
                "--request-timeout",
                "--",
                "python3",
                "server.py",
            ][..],
            &[
                "--request-timeout",
                "--server",
                "fixture",
                "stdio://",
                "--command",
                "python3",
                "server.py",
            ],
        ] {
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            let (mount, servers, timeout, _) = parse_mount(&args).unwrap();
            assert_eq!(mount, Path::new("--request-timeout"));
            assert_eq!(servers[0].command, ["python3", "server.py"]);
            assert_eq!(timeout, DEFAULT_REQUEST_TIMEOUT);
        }
    }

    #[test]
    fn legacy_named_mountpoint_can_spell_a_policy_flag() {
        for mountpoint in ["--policy-command", "--policy-timeout"] {
            for (request_options, expected) in [
                (&[][..], DEFAULT_REQUEST_TIMEOUT),
                (&["--request-timeout", "2"][..], Duration::from_secs(2)),
            ] {
                let args: Vec<_> = [mountpoint]
                    .into_iter()
                    .chain(request_options.iter().copied())
                    .chain(["--server", "a", "https://example.test"])
                    .map(OsString::from)
                    .collect();
                let (mount, servers, timeout, _) = parse_mount(&args).unwrap();
                assert_eq!(mount, Path::new(mountpoint));
                assert_eq!(timeout, expected);
                assert!(command_policy(&servers).is_none());
            }
        }
    }

    #[test]
    fn legacy_request_timeout_mountpoint_can_precede_a_credential_command() {
        let args = [
            "https://example.test",
            "--request-timeout",
            "--bearer-token-command",
            "--server",
        ]
        .map(OsString::from);
        let (mount, servers, timeout, _) = parse_mount(&args).unwrap();
        assert_eq!(mount, Path::new("--request-timeout"));
        assert_eq!(timeout, DEFAULT_REQUEST_TIMEOUT);
        assert!(servers[0].name.is_none());
        assert_eq!(
            servers[0].token_command.as_deref(),
            Some(Path::new("--server"))
        );
    }

    #[test]
    fn request_timeout_is_positive_and_does_not_consume_stdio_arguments() {
        let args = [
            "--request-timeout",
            "0.125",
            "stdio://",
            "/mount",
            "--",
            "program",
            "--request-timeout",
            "42",
        ]
        .map(OsString::from);
        let (mount, servers, timeout, _) = parse_mount(&args).unwrap();
        assert_eq!(mount, Path::new("/mount"));
        assert_eq!(timeout, Duration::from_millis(125));
        assert_eq!(servers[0].command, ["program", "--request-timeout", "42"]);
        let args = [
            "/mount",
            "--request-timeout",
            "2.5",
            "--server",
            "local",
            "https://example.com",
        ]
        .map(OsString::from);
        assert_eq!(parse_mount(&args).unwrap().2, Duration::from_millis(2500));
        let args = [
            "https://example.com",
            "/mount",
            "--resource",
            "repo://item",
            "--request-timeout",
            "0.5",
        ]
        .map(OsString::from);
        assert_eq!(parse_mount(&args).unwrap().2, Duration::from_millis(500));
        let args = ["https://example.com", "/mount"].map(OsString::from);
        assert_eq!(parse_mount(&args).unwrap().2, DEFAULT_REQUEST_TIMEOUT);
    }

    #[test]
    fn named_request_timeout_overrides_the_global_default() {
        let args = [
            "--request-timeout",
            "2.5",
            "/mount",
            "--server",
            "local",
            "stdio://",
            "--request-timeout",
            "0.125",
            "--command",
            "program",
            "--request-timeout",
            "42",
            "--server",
            "remote",
            "https://example.com",
            "--server",
            "slow",
            "https://example.net",
            "--request-timeout",
            "30",
        ]
        .map(OsString::from);
        let (_, servers, default, _) = parse_mount(&args).unwrap();
        assert_eq!(default, Duration::from_millis(2500));
        assert_eq!(
            servers[0].request_timeout(default),
            Duration::from_millis(125)
        );
        assert_eq!(servers[0].command, ["program", "--request-timeout", "42"]);
        assert_eq!(servers[1].request_timeout(default), default);
        assert_eq!(servers[2].request_timeout(default), Duration::from_secs(30));
    }

    #[test]
    fn request_timeout_rejects_missing_invalid_and_duplicate_values() {
        let flag = "--request-timeout";
        for prefix in [
            &["https://example.com", "/mount"][..],
            &["/mount", "--server", "local", "https://example.com"],
        ] {
            for (options, expected) in [
                (&[flag][..], "requires positive seconds"),
                (&[flag, "0"], "requires positive seconds"),
                (&[flag, "-1"], "requires positive seconds"),
                (&[flag, "NaN"], "requires positive seconds"),
                (&[flag, "inf"], "requires positive seconds"),
                (&[flag, "foo"], "requires positive seconds"),
                (&[flag, "1", flag, "2"], "duplicate --request-timeout"),
            ] {
                let args: Vec<_> = prefix.iter().chain(options).map(OsString::from).collect();
                let error = parse_mount(&args).err().unwrap();
                assert!(error.to_string().contains(expected), "{args:?}: {error}");
            }
        }
        let args = [
            flag,
            "1",
            "/mount",
            flag,
            "2",
            "--server",
            "name",
            "https://example.com",
        ];
        let error = parse_mount(&args.map(OsString::from)).err().unwrap();
        assert_eq!(error.to_string(), "duplicate --request-timeout");
    }

    #[test]
    fn idle_timeout_defaults_every_stdio_server_and_a_named_one_overrides_it() {
        let args = [
            "--release-after-discovery",
            "--idle-timeout",
            "600",
            "/mount",
            "--server",
            "default",
            "stdio://",
            "--command",
            "program",
            "--idle-timeout",
            "9",
            "--server",
            "never",
            "stdio://",
            "--idle-timeout",
            "0",
            "--command",
            "program",
            "--server",
            "short",
            "stdio://",
            "--idle-timeout",
            "0.5",
            "--command",
            "program",
            "--server",
            "remote",
            "https://example.com",
        ]
        .map(OsString::from);
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        assert_eq!(
            servers.iter().map(Server::idle_timeout).collect::<Vec<_>>(),
            [
                Some(Duration::from_secs(600)),
                None,
                Some(Duration::from_millis(500)),
                None
            ]
        );
        assert_eq!(servers[0].command, ["program", "--idle-timeout", "9"]);
        // Only a stdio server with an idle stop is released; the option is not a server's own.
        assert_eq!(
            servers
                .iter()
                .map(Server::releases_after_discovery)
                .collect::<Vec<_>>(),
            [true, false, true, false]
        );
        let duplicate = [
            "--release-after-discovery",
            "--release-after-discovery",
            "stdio://",
            "/mount",
            "--",
            "program",
        ]
        .map(OsString::from);
        assert_eq!(
            parse_mount(&duplicate).err().unwrap().to_string(),
            "duplicate --release-after-discovery"
        );
    }

    #[test]
    fn idle_timeout_follows_the_mountpoint_in_both_mount_forms() {
        let named = [
            "/mount",
            "--idle-timeout",
            "5",
            "--server",
            "local",
            "stdio://",
            "--command",
            "program",
        ]
        .map(OsString::from);
        assert_eq!(
            parse_mount(&named).unwrap().1[0].idle_timeout(),
            Some(Duration::from_secs(5))
        );
        let single =
            ["stdio://", "/mount", "--idle-timeout", "7", "--", "program"].map(OsString::from);
        assert_eq!(
            parse_mount(&single).unwrap().1[0].idle_timeout(),
            Some(Duration::from_secs(7))
        );
    }

    #[test]
    fn both_timeouts_may_follow_the_mountpoint_in_either_order() {
        for (first, second) in [
            (["--request-timeout", "30"], ["--idle-timeout", "600"]),
            (["--idle-timeout", "600"], ["--request-timeout", "30"]),
        ] {
            let args: Vec<_> = ["/mount"]
                .into_iter()
                .chain(first)
                .chain(second)
                .chain(["--server", "local", "stdio://", "--command", "program"])
                .map(OsString::from)
                .collect();
            assert_eq!(parse_mountpoint(&args).unwrap(), Path::new("/mount"));
            let (mount, servers, timeout, _) = parse_mount(&args).unwrap();
            assert_eq!(mount, Path::new("/mount"));
            assert_eq!(timeout, Duration::from_secs(30));
            assert_eq!(servers[0].idle_timeout(), Some(Duration::from_secs(600)));
            assert_eq!(servers[0].command, ["program"]);
        }
        let leading = [
            "--idle-timeout",
            "600",
            "--request-timeout",
            "30",
            "/mount",
            "--server",
            "local",
            "stdio://",
            "--command",
            "program",
        ]
        .map(OsString::from);
        let (mount, servers, timeout, _) = parse_mount(&leading).unwrap();
        assert_eq!(mount, Path::new("/mount"));
        assert_eq!(timeout, Duration::from_secs(30));
        assert_eq!(servers[0].idle_timeout(), Some(Duration::from_secs(600)));
        let duplicate = [
            "/mount",
            "--idle-timeout",
            "1",
            "--idle-timeout",
            "2",
            "--server",
            "local",
            "stdio://",
            "--command",
            "program",
        ]
        .map(OsString::from);
        assert_eq!(
            parse_mount(&duplicate).err().unwrap().to_string(),
            "duplicate --idle-timeout"
        );
    }

    #[test]
    fn idle_timeout_rejects_bad_values_and_a_named_http_server() {
        let flag = "--idle-timeout";
        for (options, expected) in [
            (&[flag][..], "requires seconds from 0 to 86400"),
            (&[flag, "-1"], "requires seconds from 0 to 86400"),
            (&[flag, "NaN"], "requires seconds from 0 to 86400"),
            (&[flag, "inf"], "requires seconds from 0 to 86400"),
            (&[flag, "86401"], "requires seconds from 0 to 86400"),
            (&[flag, "foo"], "requires seconds from 0 to 86400"),
            (&[flag, "1", flag, "2"], "duplicate --idle-timeout"),
        ] {
            let args: Vec<_> = ["/mount", "--server", "local", "stdio://"]
                .iter()
                .chain(options)
                .chain(&["--command", "program"])
                .map(OsString::from)
                .collect();
            let error = parse_mount(&args).err().unwrap();
            assert!(error.to_string().contains(expected), "{args:?}: {error}");
        }
        let args = [
            "/mount",
            "--server",
            "remote",
            "https://example.com",
            flag,
            "5",
        ]
        .map(OsString::from);
        let error = parse_mount(&args).err().unwrap();
        assert_eq!(
            error.to_string(),
            "--idle-timeout is only valid for stdio servers"
        );
    }

    #[test]
    fn named_mount_rejects_duplicate_names() {
        let args = [
            "/mount",
            "--server",
            "same",
            "https://example.com/mcp",
            "--server",
            "same",
            "https://example.com/mcp",
        ]
        .map(OsString::from);
        assert!(
            parse_mount(&args)
                .err()
                .unwrap()
                .to_string()
                .contains("duplicate server name")
        );
    }

    #[test]
    fn credential_and_policy_hide_all_mount_token_variables() {
        let args = [
            "--policy-command",
            "policy",
            "/mount",
            "--server",
            "helper",
            "https://example.test/helper",
            "--bearer-token-command",
            "credential",
            "--server",
            "a",
            "https://example.test/a",
            "--bearer-token-env",
            "A_TOKEN",
            "--server",
            "b",
            "https://example.test/b",
            "--bearer-token-env",
            "B_TOKEN",
        ]
        .map(OsString::from);
        let (_, mut servers, _, _) = parse_mount(&args).unwrap();
        let policy = command_policy(&servers).unwrap();
        let token_envs = token_environment(&servers);
        let connector = Connector {
            server: servers.remove(0),
            token_envs,
            cache: None,
        };
        let Some(credential::Auth::Command(helper)) = connector.auth(None) else {
            panic!("expected a credential helper");
        };
        let expected = [
            "OXMCP_BEARER_TOKEN",
            "MCPFS_BEARER_TOKEN",
            "A_TOKEN",
            "B_TOKEN",
        ];
        assert_eq!(helper.hidden_env(), expected);
        assert_eq!(policy.hidden_env(), expected);
    }

    #[test]
    fn default_token_prefers_the_new_name_and_flags_the_deprecated_one() {
        fn env<'a>(pairs: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
            |name| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        }
        let both = [("OXMCP_BEARER_TOKEN", "new"), ("MCPFS_BEARER_TOKEN", "old")];
        assert_eq!(default_env_token(env(&both)), (Some("new".into()), false));
        let legacy = [("MCPFS_BEARER_TOKEN", "old")];
        assert_eq!(default_env_token(env(&legacy)), (Some("old".into()), true));
        assert_eq!(default_env_token(env(&[])), (None, false));
    }

    #[test]
    fn explicit_bearer_token_env_naming_a_default_variable_resolves_from_the_snapshot() {
        // After take_token_env the default names exist only in the snapshot.
        for (name, expected) in [
            ("OXMCP_BEARER_TOKEN", "new"),
            ("MCPFS_BEARER_TOKEN", "old"),
            ("My_Service_Token", "custom"),
            #[cfg(windows)]
            ("oxmcp_bearer_token", "new"),
            #[cfg(windows)]
            ("Mcpfs_Bearer_Token", "old"),
            #[cfg(not(windows))]
            ("oxmcp_bearer_token", "distinct"),
        ] {
            let args = [
                "/mnt",
                "--server",
                "a",
                "https://example.invalid",
                "--bearer-token-env",
                name,
            ]
            .map(OsString::from);
            let (_, servers, _, _) = parse_mount(&args).unwrap();
            let token = servers[0]
                .bearer_token_with(|key| match key {
                    "OXMCP_BEARER_TOKEN" => Some("new".into()),
                    "MCPFS_BEARER_TOKEN" => Some("old".into()),
                    "My_Service_Token" => Some("custom".into()),
                    "oxmcp_bearer_token" => Some("distinct".into()),
                    _ => None,
                })
                .unwrap();
            assert_eq!(token.as_deref().map(String::as_str), Some(expected));
        }
    }

    // Mutation: drop the `legacy_token_reported` swap in `bearer_token_with` -> the second count is 2.
    #[test]
    fn the_deprecated_default_token_name_is_reported_once_per_server() {
        let captured = crate::Captured::start();
        let args = ["https://example.invalid", "/mnt"].map(OsString::from);
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let legacy = |name: &str| (name == LEGACY_TOKEN_ENV).then(|| "old".to_owned());
        for _ in 0..3 {
            let token = servers[0].bearer_token_with(legacy).unwrap();
            assert_eq!(token.as_ref().map(|token| token.as_str()), Some("old"));
        }
        assert_eq!(
            captured.lines(),
            ["MCPFS_BEARER_TOKEN is deprecated, use OXMCP_BEARER_TOKEN"]
        );
    }

    fn mount_args(extra: &[&str]) -> Vec<OsString> {
        ["/mnt", "--server", "a", "https://example.invalid"]
            .into_iter()
            .chain(extra.iter().copied())
            .map(Into::into)
            .collect()
    }

    /// The state the timeout spelling must not change: mountpoint, per-server deadlines, default.
    fn timeout_state(args: &[&str]) -> (PathBuf, Vec<Option<Duration>>, Duration) {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let (mount, servers, default, _) = parse_mount(&args).unwrap();
        (
            mount.to_path_buf(),
            servers
                .iter()
                .map(|server| server.request_timeout)
                .collect(),
            default,
        )
    }

    fn spell<'a>(args: &[&'a str], flag: &'a str) -> Vec<&'a str> {
        args.iter()
            .map(|arg| if *arg == "FLAG" { flag } else { arg })
            .collect()
    }

    #[test]
    fn tool_timeout_alias_sets_the_same_state_as_request_timeout() {
        let uri = "https://a.invalid/alpha/mcp";
        let positions: [&[&str]; 3] = [
            // before the mountpoint
            &["FLAG", "120", "/m", "--server", "alpha", uri],
            // between the mountpoint and the first --server
            &["/m", "FLAG", "120", "--server", "alpha", uri],
            // after a server's URI
            &["/m", "--server", "alpha", uri, "FLAG", "120"],
        ];
        for args in positions {
            let canonical = timeout_state(&spell(args, "--request-timeout"));
            let alias = timeout_state(&spell(args, "--tool-timeout"));
            assert_eq!(alias, canonical, "{args:?}");
            assert!(
                canonical.1[0] == Some(Duration::from_secs(120))
                    || canonical.2 == Duration::from_secs(120),
                "the flag was not applied: {args:?}"
            );
        }
    }

    #[test]
    fn legacy_fork_argv_parses() {
        check_legacy_fork_argv("--bearer-token-env", "FIRST_TOKEN", "SECOND_TOKEN");
        #[cfg(unix)]
        check_legacy_fork_argv("--bearer-token-file", "/t1", "/t2");
    }

    fn check_legacy_fork_argv(flag: &str, first: &str, second: &str) {
        let args: Vec<OsString> = [
            "/m",
            "--tool-timeout",
            "120",
            "--server",
            "alpha",
            "https://a.invalid/alpha/mcp",
            flag,
            first,
            "--server",
            "beta",
            "https://a.invalid/beta/mcp",
            "--exclude-tool",
            "write_thing",
            flag,
            second,
        ]
        .map(OsString::from)
        .into();
        let (mount, servers, default, _) = parse_mount(&args).unwrap();
        assert_eq!(mount, Path::new("/m"));
        assert_eq!(servers.len(), 2);
        for server in &servers {
            assert_eq!(server.request_timeout(default), Duration::from_secs(120));
        }
        assert!(servers[0].tool_filter.deny.is_empty());
        assert_eq!(servers[1].tool_filter.deny, ["write_thing"]);
        if flag == "--bearer-token-env" {
            assert_eq!(servers[0].token_env.as_deref(), Some(first));
            assert_eq!(servers[1].token_env.as_deref(), Some(second));
        } else {
            assert!(servers.iter().all(Server::has_token_file));
        }
    }

    #[test]
    fn request_timeout_rejects_zero_negative_nan_and_more_than_an_hour() {
        let parse = |seconds: &str| {
            parse_mount(&mount_args(&["--request-timeout", seconds]))
                .map(|(_, servers, _, _)| servers)
        };
        // Mutation: converting before comparing (the old order) makes this RED BY ASSERTION.
        for bad in [
            "0",
            "-1",
            "nan",
            "1e-10",
            "3600.0000000001",
            "3600.5",
            "1e9",
        ] {
            let error = parse(bad)
                .err()
                .unwrap_or_else(|| panic!("{bad} was accepted"));
            assert!(
                error
                    .to_string()
                    .contains("requires positive seconds up to 3600"),
                "{bad}: {error}"
            );
        }
        for (good, expected) in [
            ("0.3", Duration::from_millis(300)),
            ("3600", MAX_REQUEST_TIMEOUT),
        ] {
            let servers = parse(good).unwrap();
            assert_eq!(servers[0].request_timeout, Some(expected), "{good}");
        }
        // The alias goes through the same bound.
        assert!(parse_mount(&mount_args(&["--tool-timeout", "3601"])).is_err());
    }

    #[test]
    fn both_spellings_for_one_scope_is_a_duplicate() {
        for args in [
            mount_args(&["--tool-timeout", "5", "--request-timeout", "5"]),
            mount_args(&["--request-timeout", "5", "--tool-timeout", "5"]),
            [
                "--tool-timeout",
                "5",
                "/m",
                "--request-timeout",
                "5",
                "--server",
                "a",
                "https://a.invalid",
            ]
            .map(OsString::from)
            .into(),
        ] {
            let error = parse_mount(&args).err().unwrap();
            assert!(error.to_string().contains("duplicate"), "{args:?}: {error}");
        }
    }

    #[test]
    fn exclude_tool_alias_pushes_onto_the_deny_list() {
        let args = mount_args(&[
            "--exclude-tool",
            "x",
            "--deny-tool",
            "y",
            "--allow-tool",
            "z",
            "--exclude-tool",
            "w",
        ]);
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        assert_eq!(servers[0].tool_filter.deny, ["x", "y", "w"]);
        assert_eq!(servers[0].tool_filter.allow, ["z"]);
        let error = parse_mount(&mount_args(&["--exclude-tool"])).err().unwrap();
        assert!(
            error
                .to_string()
                .contains("--exclude-tool requires a pattern")
        );
    }

    #[test]
    fn deprecated_flags_warn_once_each() {
        let captured = crate::Captured::start();
        // Each alias is used several times, at mount level and per server.
        let args: Vec<OsString> = [
            "--tool-timeout",
            "9",
            "/m",
            "--server",
            "a",
            "https://a.invalid",
            "--tool-timeout",
            "8",
            "--exclude-tool",
            "x",
            "--exclude-tool",
            "y",
            "--server",
            "b",
            "https://b.invalid",
            "--exclude-tool",
            "z",
        ]
        .map(OsString::from)
        .into();
        parse_mount(&args).unwrap();
        assert_eq!(
            captured.lines(),
            [
                "--tool-timeout is deprecated, use --request-timeout",
                "--exclude-tool is deprecated, use --deny-tool",
            ]
        );
        // The canonical spellings print nothing.
        let quiet = crate::Captured::start();
        parse_mount(&mount_args(&["--request-timeout", "5", "--deny-tool", "x"])).unwrap();
        assert!(quiet.lines().is_empty(), "{:?}", quiet.lines());
    }

    #[test]
    fn a_server_takes_exactly_one_token_source() {
        // The env and command pair parses on every platform.
        let error = format!(
            "{:#}",
            parse_mount(&mount_args(&[
                "--bearer-token-env",
                "TOK",
                "--bearer-token-command",
                "/helper",
            ]))
            .err()
            .expect("two sources must be refused")
        );
        assert!(error.contains("only one of"), "{error}");

        let file_pairs = [
            ["--bearer-token-file", "/t", "--bearer-token-env", "TOK"],
            ["--bearer-token-env", "TOK", "--bearer-token-file", "/t"],
            [
                "--bearer-token-file",
                "/t",
                "--bearer-token-command",
                "/helper",
            ],
            [
                "--bearer-token-command",
                "/helper",
                "--bearer-token-file",
                "/t",
            ],
        ];
        for pair in file_pairs {
            let error = format!(
                "{:#}",
                parse_mount(&mount_args(&pair))
                    .err()
                    .expect("two sources must be refused")
            );
            if cfg!(unix) {
                assert!(error.contains("only one of"), "{error}");
            } else {
                // The file source does not exist here; the flag is refused first.
                assert!(error.contains("not supported on this platform"), "{error}");
            }
        }
        let stdio: Vec<OsString> = [
            "/mnt",
            "--server",
            "a",
            "stdio://",
            "--bearer-token-file",
            "/t",
            "--command",
            "x",
        ]
        .map(Into::into)
        .into();
        assert!(parse_mount(&stdio).is_err());
    }

    /// Mount one failing server and return the detail of its `failed` status line.
    async fn degraded_detail(extra: &[&str], uri: &str) -> String {
        let args: Vec<OsString> = ["/mnt", "--server", "api", uri]
            .into_iter()
            .chain(extra.iter().copied())
            .map(Into::into)
            .collect();
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let Mounted { sessions, .. } = start_servers(
            servers,
            NamingPolicy::Posix,
            ToolForm::bash("oxmcp-tool"),
            std::future::pending(),
            crate::ScriptMode::Bash,
            false,
        )
        .await
        .unwrap()
        .expect("a failed server must not fail the mount");
        let snapshot = sessions.supervisors[0].snapshot();
        assert_eq!(snapshot.phase, Phase::Stopped);
        snapshot
            .failure
            .expect("startup must fail: nothing serves these URLs")
    }

    #[tokio::test]
    async fn a_bearer_token_over_plain_http_to_a_remote_host_degrades_the_server() {
        // The helper never runs: the transport check comes first.
        let command = ["--bearer-token-command", "/nonexistent-helper"];
        for uri in [
            "http://example.invalid/mcp",
            "http://10.1.2.3:8080/mcp",
            "http://[2001:db8::1]/mcp",
            "http://localhost.example.invalid/mcp",
        ] {
            let error = degraded_detail(&command, uri).await;
            assert!(
                error.contains("api: refusing to send a bearer token over plain http"),
                "{uri}: {error}"
            );
        }
        // Loopback and https are not refused by the check (they fail later, on connect).
        for uri in [
            "http://127.0.0.1:1/mcp",
            "http://127.9.9.9:1/mcp",
            "http://localhost:1/mcp",
            "http://LOCALHOST:1/mcp",
            "http://[::1]:1/mcp",
            "https://127.0.0.1:1/mcp",
            "https://example.invalid/mcp",
        ] {
            let error = degraded_detail(&command, uri).await;
            assert!(!error.contains("plain http"), "{uri}: {error}");
        }
    }

    #[tokio::test]
    async fn a_bearer_token_combined_with_url_credentials_degrades_the_server() {
        let command = ["--bearer-token-command", "/nonexistent-helper"];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = format!("http://user@{}/mcp", listener.local_addr().unwrap());
        for uri in ["https://user:hunter2@example.invalid/mcp", local.as_str()] {
            let error = degraded_detail(&command, uri).await;
            assert!(
                error.contains("api: a bearer token cannot be combined"),
                "{uri}: {error}"
            );
            assert!(!error.contains("hunter2"), "{error}");
        }
        assert!(
            futures::FutureExt::now_or_never(listener.accept()).is_none(),
            "the server was dialled despite the refused token"
        );
        // Without a token source the URL is the caller's business.
        let error = degraded_detail(&[], "http://user:pw@127.0.0.1:1/mcp").await;
        assert!(!error.contains("bearer token"), "{error}");
        let error = degraded_detail(&[], "http://127.0.0.1:1/mcp?key=sekret").await;
        assert!(error.contains("127.0.0.1"), "{error}");
        assert!(!error.contains("sekret"), "{error}");
    }

    /// The handshake of a mount started with a token file reaches the server with the file's
    /// token in exactly one Authorization header: the file source survives the hand-off from
    /// `Server::auth` through `mcp::connect` into the HTTP client.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_mounted_token_file_authorizes_the_first_request() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "handshake-token\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
        let serve = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut seen = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !seen.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0);
                seen.extend_from_slice(&chunk[..read]);
            }
            socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            String::from_utf8_lossy(&seen).to_lowercase()
        };
        let extra = ["--bearer-token-file", path.to_str().unwrap()];
        let start = degraded_detail(&extra, &uri);
        // Only the first request matters; startup may keep retrying after it.
        let headers = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            tokio::select! {
                headers = serve => headers,
                error = start => panic!("startup ended before any request: {error}"),
            }
        })
        .await
        .expect("the first request must arrive");
        assert_eq!(
            headers.matches("\r\nauthorization:").count(),
            1,
            "{headers}"
        );
        assert!(
            headers.contains("\r\nauthorization: bearer handshake-token\r\n"),
            "{headers}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_proxy_never_receives_the_token_of_a_loopback_server() {
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        proxy.set_nonblocking(true).unwrap();
        let address = format!("http://{}", proxy.local_addr().unwrap());
        // The HTTP client reads the proxy variables of its process.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "session::tests::a_mounted_token_file_authorizes_the_first_request",
            ])
            .env("HTTP_PROXY", &address)
            .env("http_proxy", &address)
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .output()
            .unwrap();
        assert!(
            proxy
                .accept()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock),
            "the proxy was dialled"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_token_file_over_plain_http_to_a_remote_host_degrades_the_server() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "fixture-token\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let error = degraded_detail(
            &["--bearer-token-file", path.to_str().unwrap()],
            "http://example.invalid/mcp",
        )
        .await;
        assert!(
            error.contains("api: refusing to send a bearer token over plain http"),
            "{error}"
        );
        assert!(!error.contains("fixture-token"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn token_file_is_scoped_to_its_server() {
        let args = [
            "/mount",
            "--server",
            "a",
            "https://example.invalid/a",
            "--bearer-token-file",
            "/run/a.token",
            "--server",
            "b",
            "https://example.invalid/b",
            "--bearer-token-env",
            "B_TOKEN",
        ]
        .map(OsString::from);
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        assert_eq!(
            servers[0].token_file.as_ref().map(|file| file.path()),
            Some(Path::new("/run/a.token"))
        );
        assert!(servers[0].token_env.is_none());
        assert!(servers[1].token_file.is_none());
        assert_eq!(servers[1].token_env.as_deref(), Some("B_TOKEN"));
        assert!(servers[0].bearer_token().unwrap().is_none());

        let single = [
            "https://example.invalid/mcp",
            "/mount",
            "--bearer-token-file",
            "/t",
        ]
        .map(OsString::from);
        assert!(parse_mount(&single).unwrap().1[0].token_file.is_some());

        let duplicate = [
            "/m",
            "--server",
            "a",
            "https://example.invalid/y",
            "--bearer-token-file",
            "/t",
            "--bearer-token-file",
            "/u",
        ]
        .map(OsString::from);
        assert!(parse_mount(&duplicate).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unusable_token_file_degrades_the_server_naming_it_and_the_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "hunter2hunter2\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        // A refused server must never be dialled: the listener's backlog sees any attempt.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}/mcp", listener.local_addr().unwrap());
        let text = degraded_detail(&["--bearer-token-file", path.to_str().unwrap()], &uri).await;
        assert!(
            futures::FutureExt::now_or_never(listener.accept()).is_none(),
            "the server was dialled despite the unusable token file"
        );
        assert!(text.contains("bearer token for api"), "{text}");
        assert!(text.contains(path.to_str().unwrap()), "{text}");
        assert!(!text.contains("hunter2"), "{text}");
    }

    #[tokio::test]
    async fn a_failed_discovery_keeps_none_of_its_catalog_charges() {
        use crate::catalog_budget::CatalogBudget;
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let python = if cfg!(windows) { "python" } else { "python3" };
        let args = vec![
            OsString::from("/mnt"),
            OsString::from("--server"),
            OsString::from("a"),
            OsString::from("stdio://"),
            OsString::from("--command"),
            OsString::from(python),
            script.into_os_string(),
            OsString::from("--fail-tools-page-2"),
        ];
        let (_, mut servers, _, _) = parse_mount(&args).unwrap();
        let server = servers.pop().unwrap();
        let paths = tree::Paths::for_mount(1, false).unwrap().pop().unwrap();
        let bytes = paths.bytes.clone();
        let before = paths.bytes.remaining();
        let (_cancel, cancelled) = watch::channel(());
        let started = start_server(
            server,
            Arc::from([]),
            cancelled,
            &ToolForm::bash("oxmcp-tool"),
            paths,
        )
        .await
        .unwrap();
        let error = started.supervisor.snapshot().failure.unwrap();
        assert!(error.contains("tools page 2"), "{error}");
        let probe = CatalogBudget::with_limit(before);
        tree::Tree::empty(probe.clone(), NamingPolicy::Posix).unwrap();
        let empty_cost = before - probe.remaining();
        assert_eq!(bytes.remaining(), before - empty_cost);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_an_installed_catalog_can_publish_updates() {
        use crate::tests::{refusing_once, vfs_over};
        let dir = tempfile::tempdir().unwrap();
        let mut args: Vec<OsString> = ["/mnt", "--server", "docs"].map(Into::into).into();
        args.extend(refusing_once(&dir.path().join("started")));
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let tools = ToolForm::bash("oxmcp-tool");
        let mut mount = start_servers(
            servers,
            NamingPolicy::Posix,
            tools.clone(),
            std::future::pending(),
            crate::ScriptMode::Bash,
            false,
        )
        .await
        .unwrap()
        .unwrap();
        let mut vfs = vfs_over(crate::View::new(mount.tree, SystemTime::now()));
        vfs.supervisors = mount.sessions.supervisors.clone();
        let vfs = Arc::new(vfs);
        let weak = Arc::downgrade(&vfs);
        mount.sessions.mount.set(weak.clone()).unwrap();
        let retry = mount.retries.pop().unwrap().unwrap();
        let mut cancel = mount.sessions.cancel.subscribe();

        // Leave enough room for discovery but none for the merged search script.
        let connector = &retry.connector;
        let updates = connector.server.updates.as_ref().unwrap();
        let paths = retry.paths.for_replay();
        let reservation = paths.reservation();
        let held = paths.bytes.child();
        let (tree, session, _) = connect_server(connector, &mut cancel, &tools, paths, None)
            .await
            .unwrap();
        let rejected = Live::new(connector, session, None, None);
        held.charge(held.remaining()).unwrap();
        let Err(Refusal::Graft(link, _)) = vfs.install(0, tree, &tools, rejected) else {
            panic!("the exhausted mount must reject the graft");
        };
        stop_link(&link).await;
        held.refund();
        reservation.release();
        assert!(
            !updates.accepts(None),
            "the rejected catalog owns no updates"
        );
        assert_eq!(vfs.view().number(), 0);

        assert!(matches!(
            rediscover(&retry, 0, &weak, &tools, &mut cancel, None).await,
            Attempt::Done
        ));
        assert!(
            updates.accepts(None),
            "the installed catalog owns its updates"
        );
        let view = vfs.view();
        assert_eq!(view.number(), 1);
        let root = view.node(view.server_root(0)).unwrap();
        let tools = view.node(view.child(root, "tools").unwrap()).unwrap();
        assert!(view.child(tools, "do_stuff").is_some());
        mount.sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn failed_retries_keep_none_of_their_catalog_charges() {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let python = if cfg!(windows) { "python" } else { "python3" };
        let args = vec![
            OsString::from("/mnt"),
            OsString::from("--server"),
            OsString::from("a"),
            OsString::from("stdio://"),
            OsString::from("--command"),
            OsString::from(python),
            script.into_os_string(),
            OsString::from("--fail-tools-page-2"),
        ];
        let (_, mut servers, _, _) = parse_mount(&args).unwrap();
        let server = servers.pop().unwrap();
        let paths = tree::Paths::for_mount(1, false).unwrap().pop().unwrap();
        let bytes = paths.bytes.clone();
        let tools = ToolForm::bash("oxmcp-tool");
        let (_cancel, cancelled) = watch::channel(());
        let started = start_server(server, Arc::from([]), cancelled.clone(), &tools, paths)
            .await
            .unwrap();
        let retry = started.retry.expect("a failed server has a retry");
        let (bytes_left, nodes_left) = (
            bytes.remaining(),
            retry.paths.reservation().remaining_nodes(),
        );
        for _ in 0..2 {
            let mut cancelled = cancelled.clone();
            let Attempt::Failed(error) =
                rediscover(&retry, 0, &Weak::new(), &tools, &mut cancelled, None).await
            else {
                panic!("the server fails its discovery every time");
            };
            assert!(error.contains("tools page 2"), "{error}");
            assert_eq!(bytes.remaining(), bytes_left);
            assert_eq!(retry.paths.reservation().remaining_nodes(), nodes_left);
        }
    }

    // Mutation: write the recording with `settle` in `rediscover`, not `publish` -> this goes RED.
    #[tokio::test]
    async fn a_retried_server_sets_aside_the_share_of_every_server_that_reads_its_cache_file() {
        check_shared_recording(false).await;
    }

    // Mutation: a deferred reader that reserves zero bytes misses the search script.
    #[tokio::test]
    async fn first_discovery_charges_only_the_unpaid_projection_of_its_own_reader() {
        check_shared_recording(true).await;
    }

    async fn check_shared_recording(deferred: bool) {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("fail");
        std::fs::write(&marker, b"").unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let script = "if [ -e \"$1\" ]; then exit 1; fi; exec python3 \"$2\" --modern";
        let mut args: Vec<OsString> = [OsStr::new("--cache-dir"), dir.path().as_os_str()]
            .map(Into::into)
            .into();
        args.push("/mount".into());
        for name in ["a", "b"] {
            args.extend(
                [
                    "--server",
                    name,
                    "stdio://",
                    "--command",
                    "sh",
                    "-c",
                    script,
                    "sh",
                ]
                .map(OsString::from),
            );
            args.extend([marker.as_os_str(), fixture.as_os_str()].map(OsString::from));
        }
        let tools = ToolForm::bash("oxmcp-tool");
        let (_cancel, cancelled) = watch::channel(());
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let mut retries = Vec::new();
        for (server, paths) in servers
            .into_iter()
            .zip(tree::Paths::for_mount(2, true).unwrap())
        {
            let started = start_server(server, Arc::from([]), cancelled.clone(), &tools, paths)
                .await
                .unwrap();
            retries.push(started.retry.expect("a failed server has a retry"));
        }
        let (_, servers, _, _) = parse_mount(&args).unwrap();
        let options = crate::MountOptions::posix("oxmcp-tool");
        let (vfs, sessions) = Vfs::connect(servers, options, None).await.unwrap();
        std::fs::remove_file(&marker).unwrap();

        let mut cancelled = cancelled.clone();
        retries[0]
            .first
            .store(deferred, std::sync::atomic::Ordering::Relaxed);
        let pool = &retries[0].paths.bytes;
        let before = pool.remaining();
        let attempt = rediscover(
            &retries[0],
            0,
            &Arc::downgrade(&vfs),
            &tools,
            &mut cancelled,
            None,
        )
        .await;
        assert!(matches!(attempt, Attempt::Done));
        let first = retries[0].revalidation.as_ref().unwrap();
        assert!(recorded(first));
        let share = retries[0]
            .paths
            .taken()
            .expect("the retried server's share");
        let sibling = retries[1]
            .paths
            .taken()
            .expect("the other reader's full share");
        sessions.shutdown().await.unwrap();
        drop(vfs);
        if deferred {
            // Dropping the mounted view refunds the scoped search script. The
            // pool now reflects just the permanent cost of installing the tools.
            let paid = before - pool.remaining();
            let stored = catalog_cache::load(&first.cache.dir, &first.cache.key).unwrap();
            let paths = tree::Paths::for_mount(2, true).unwrap().remove(0);
            let (full, scoped) = measure_replay(first, stored.recording, paths).await;
            assert_eq!(sibling, full);
            let unpaid = full.0 - paid;
            assert!(scoped > 0 && unpaid >= scoped);
            assert_eq!(share.0, unpaid);
            assert!(share.0 < sibling.0);
            assert_eq!(share.1, 0);
            assert!(sibling.1 > 0);
        } else {
            assert_eq!(sibling, share);
        }
    }

    // Mutation: drop the `replayed.release()` call in `start_server` -> this goes RED.
    #[tokio::test]
    async fn a_discarded_replay_leaves_the_budgets_as_they_were() {
        use crate::catalog_budget::CatalogBudget;
        let cache = tempfile::tempdir().unwrap();
        let marker = cache.path().join("fail");
        let args = crate::tests::cached_fixture_args(cache.path(), &marker, "");
        let (_cancel, cancelled) = watch::channel(());
        let tools = ToolForm::bash("oxmcp-tool");
        let start = |limit: usize| {
            let (_, mut servers, _, _) = parse_mount(&args).unwrap();
            let mut paths = tree::Paths::for_mount(1, false).unwrap().pop().unwrap();
            paths.bytes = CatalogBudget::with_limit(limit);
            (servers.pop().unwrap(), paths)
        };
        let (server, paths) = start(1 << 30);
        let started = start_server(server, Arc::from([]), cancelled.clone(), &tools, paths)
            .await
            .unwrap();
        assert_eq!(started.supervisor.snapshot().phase, Phase::Running);
        started.supervisor.shutdown().await.unwrap();

        // With the marker the replay is the only build: one byte less than it needs makes it
        // fail part-way.
        std::fs::write(&marker, b"").unwrap();
        let (server, paths) = start(1 << 30);
        let bytes = paths.bytes.clone();
        let started = start_server(server, Arc::from([]), cancelled.clone(), &tools, paths)
            .await
            .unwrap();
        assert_eq!(started.supervisor.snapshot().phase, Phase::Stopped);
        assert_eq!(started.supervisor.snapshot().failure, None);
        let limit = (1 << 30) - bytes.remaining() - 1;
        let (server, paths) = start(limit);
        let bytes = paths.bytes.clone();
        let shared = paths.reservation();
        let nodes = shared.remaining_nodes();
        let started = start_server(server, Arc::from([]), cancelled, &tools, paths)
            .await
            .expect("the empty fallback must fit what the discarded replay released");
        assert!(started.supervisor.snapshot().failure.is_some());
        let probe = CatalogBudget::with_limit(limit);
        tree::Tree::empty(probe.clone(), NamingPolicy::Posix).unwrap();
        assert_eq!(bytes.remaining(), probe.remaining());
        assert_eq!(shared.remaining_nodes(), nodes);
    }

    // Mutation: restore the unconditional `report(format_args!("{error}"))` -> the first assertion goes RED.
    #[tokio::test]
    async fn startup_cancellation_is_not_reported_as_a_failure() {
        let cache = tempfile::tempdir().unwrap();
        let marker = cache.path().join("fail");
        let args = crate::tests::cached_fixture_args(cache.path(), &marker, "");
        // The select is biased and polls the cancel first, so a set cancel wins before any connect.
        let (cancel, cancelled) = watch::channel(());
        cancel.send_replace(());
        let captured = crate::Captured::start();
        let (_, mut servers, _, _) = parse_mount(&args).unwrap();
        let paths = tree::Paths::for_mount(1, false).unwrap().pop().unwrap();
        let started = start_server(
            servers.pop().unwrap(),
            Arc::from([]),
            cancelled,
            &ToolForm::bash("oxmcp-tool"),
            paths,
        )
        .await
        .unwrap();
        assert!(captured.lines().is_empty(), "{:?}", captured.lines());
        let error = started.supervisor.snapshot().failure.unwrap();
        assert!(error.contains("startup cancelled"), "{error}");
    }

    #[tokio::test]
    async fn a_real_startup_failure_is_reported() {
        let args: Vec<OsString> = ["stdio://", "/mount", "--", "/nonexistent/oxmcp-test-server"]
            .map(Into::into)
            .into();
        let (_cancel, cancelled) = watch::channel(());
        let captured = crate::Captured::start();
        let (_, mut servers, _, _) = parse_mount(&args).unwrap();
        let paths = tree::Paths::for_mount(1, false).unwrap().pop().unwrap();
        let started = start_server(
            servers.pop().unwrap(),
            Arc::from([]),
            cancelled,
            &ToolForm::bash("oxmcp-tool"),
            paths,
        )
        .await
        .unwrap();
        assert!(started.supervisor.snapshot().failure.is_some());
        assert_eq!(captured.lines().len(), 1, "{:?}", captured.lines());
    }

    // The revalidation of the fixture server, which the cache directory `dir` is for.
    fn fixture_revalidation(dir: &Path, template: tree::Paths) -> Arc<Revalidation> {
        let marker = dir.join("fail");
        let args = crate::tests::cached_fixture_args(dir, &marker, "");
        let (_, mut servers, _, _) = parse_mount(&args).unwrap();
        let server = servers.pop().unwrap();
        let cache = server
            .cache(&server.bearer_token())
            .expect("the fixture is cached");
        Revalidation::new(
            Arc::new(Connector {
                server,
                token_envs: Arc::from([]),
                cache: Some(cache.clone()),
            }),
            cache,
            None,
            template,
            ToolForm::bash("oxmcp-tool"),
        )
    }

    fn one_server() -> tree::Paths {
        tree::Paths::for_mount(1, false).unwrap().pop().unwrap()
    }

    fn recorded(revalidation: &Revalidation) -> bool {
        catalog_cache::load(&revalidation.cache.dir, &revalidation.cache.key).is_some()
    }

    #[tokio::test]
    async fn a_catalog_the_mount_could_not_finish_building_is_not_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let probe = fixture_revalidation(dir.path(), one_server());
        let session = probe.connector.open(None).await.unwrap().session;

        // What building the tree takes from the pool, and what finishing it takes after that.
        let paths = one_server().restarted().unwrap();
        let (budget, server) = (paths.bytes.clone(), &probe.connector.server);
        let full = budget.remaining();
        let source = mcp::Source::live(session.peer().clone()).unwrap();
        let tree = mcp::catalog(
            server.label(),
            &source,
            &server.resources,
            &server.tool_filter,
            &probe.tools,
            paths,
        )
        .await
        .unwrap();
        let built = full - budget.remaining();
        let mounted = finalize(vec![(None, tree)], &probe.tools).unwrap();
        let finished = full - budget.remaining();
        drop(mounted);
        assert!(finished > built);

        let short =
            fixture_revalidation(dir.path(), one_server().tightened((built + finished) / 2));
        let error = short
            .run(session.peer(), None, &Arc::default())
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("byte limit"), "{error:#}");
        assert!(!recorded(&short));

        let exact = fixture_revalidation(dir.path(), one_server().tightened(finished));
        assert_eq!(
            exact
                .run(session.peer(), None, &Arc::default())
                .await
                .unwrap(),
            CatalogState::Changed
        );
        assert!(recorded(&exact));
        session.cancel().await.unwrap();
    }

    // Two servers of one mount, with a cache directory each or with the same one, a live
    // session to fetch from, and what the catalog takes from the mount in each projection.
    struct Pair {
        first: Arc<Revalidation>,
        second: Arc<Revalidation>,
        cost: (usize, usize),
        session: mcp::Session,
        _dirs: Vec<tempfile::TempDir>,
    }

    // Measure the full replay and how much of it is released with the search script.
    async fn measure_replay(
        probe: &Revalidation,
        recording: mcp::Recording,
        paths: tree::Paths,
    ) -> ((usize, usize), usize) {
        let (budget, attempt) = (paths.bytes.clone(), paths.reservation());
        let before = budget.remaining();
        let server = &probe.connector.server;
        let tree = mcp::catalog(
            server.label(),
            &mcp::Source::replay(recording),
            &server.resources,
            &server.tool_filter,
            &probe.tools,
            paths,
        )
        .await
        .unwrap();
        let mounted = finalize(vec![(server.name.clone(), tree)], &probe.tools).unwrap();
        let remaining = budget.remaining();
        drop(mounted);
        let scoped = budget.remaining() - remaining;
        ((before - remaining, attempt.nodes()), scoped)
    }

    async fn pair(shared: bool, leave: impl FnOnce(usize, usize) -> (usize, usize)) -> Pair {
        let dirs: Vec<_> = (0..if shared { 1 } else { 2 })
            .map(|_| tempfile::tempdir().unwrap())
            .collect();
        let dir = |index: usize| dirs[index.min(dirs.len() - 1)].path();
        let probe = fixture_revalidation(dir(0), one_server());
        let session = probe.connector.open(None).await.unwrap().session;
        let recording = probe.fetch(session.peer()).await.unwrap();

        let paths = tree::Paths::for_mount(2, false).unwrap().remove(0);
        let (cost, _) = measure_replay(&probe, recording, paths).await;
        assert!(cost.1 >= 2);

        let mount = tree::Paths::for_mount(2, false).unwrap();
        let (bytes, nodes) = leave(cost.0, cost.1);
        mount[0].leave(bytes, nodes);
        Pair {
            first: fixture_revalidation(dir(0), mount[0].restarted().unwrap()),
            second: fixture_revalidation(dir(1), mount[1].restarted().unwrap()),
            cost,
            session,
            _dirs: dirs,
        }
    }

    // Mutation: make `Revalidation::reserve` drop the finalized tree before it reads the cost
    // (`finalize(..)?;` with no binding) -> the search script is refunded first, the cost falls short
    // of `pair.cost`, and this goes RED by assertion. The single-server tests cannot see it: `reserve`
    // returns before it reserves anything when the mount has fewer than two servers.
    #[tokio::test]
    async fn changed_catalogs_of_one_mount_are_held_to_what_the_mount_has_left_together() {
        // Room for one changed catalog and a half in bytes, and plenty of nodes: only the bytes
        // can refuse the second.
        let pair = pair(false, |bytes, nodes| (bytes + bytes / 2, nodes * 4)).await;
        let stopped = Arc::default();

        pair.first
            .run(pair.session.peer(), None, &stopped)
            .await
            .unwrap();
        assert!(recorded(&pair.first));
        assert_eq!(pair.first.template.taken(), Some(pair.cost));
        let error = pair
            .second
            .run(pair.session.peer(), None, &stopped)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("left after the other servers' changed catalogs"),
            "{error:#}"
        );
        assert!(!recorded(&pair.second));
        assert_eq!(pair.second.template.taken(), None);
        pair.session.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn returning_to_the_mounted_catalog_still_charges_for_the_replacement() {
        let pair = pair(false, |bytes, nodes| (bytes + bytes / 2, nodes * 4)).await;
        let mounted = pair
            .first
            .fetch(pair.session.peer())
            .await
            .unwrap()
            .digest();
        let first = Arc::into_inner(pair.first).unwrap();
        let first = Revalidation::new(
            first.connector,
            first.cache,
            Some(mounted),
            first.template,
            first.tools,
        );
        let previous = serde_json::from_value(serde_json::json!({
            "capabilities": {"resources": true, "tools": true, "skills": null},
            "pages": []
        }))
        .unwrap();
        catalog_cache::store(&first.cache.dir, &first.cache.key, None, &previous).unwrap();
        assert_ne!(
            catalog_cache::load(&first.cache.dir, &first.cache.key)
                .unwrap()
                .recording
                .digest(),
            mounted
        );
        let stopped = Arc::default();
        assert_eq!(
            first
                .run(pair.session.peer(), None, &stopped)
                .await
                .unwrap(),
            CatalogState::Current
        );
        assert_eq!(
            catalog_cache::load(&first.cache.dir, &first.cache.key)
                .unwrap()
                .recording
                .digest(),
            mounted
        );
        assert_eq!(first.template.taken(), Some(pair.cost));
        let error = pair
            .second
            .run(pair.session.peer(), None, &stopped)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("left after the other servers"),
            "{error:#}"
        );
        pair.session.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn the_nodes_a_changed_catalog_projects_count_against_the_mount_too() {
        let pair = pair(false, |bytes, nodes| (bytes * 4, nodes - 1)).await;
        let error = pair
            .first
            .run(pair.session.peer(), None, &Arc::default())
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains(&format!("and {} nodes left", pair.cost.1 - 1)),
            "{error:#}"
        );
        assert!(!recorded(&pair.first));
        pair.session.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn a_catalog_that_could_not_be_written_gives_back_what_it_took() {
        let pair = pair(false, |bytes, nodes| (bytes + bytes / 2, nodes + nodes / 2)).await;
        let file = tempfile::NamedTempFile::new().unwrap();
        // The cache directory is a file, so the write fails after the reservation.
        let unwritable =
            fixture_revalidation(file.path(), pair.first.template.restarted().unwrap());
        assert!(
            unwritable
                .run(pair.session.peer(), None, &Arc::default())
                .await
                .is_err()
        );
        assert_eq!(pair.first.template.taken(), None);

        pair.second
            .run(pair.session.peer(), None, &Arc::default())
            .await
            .unwrap();
        assert!(recorded(&pair.second));
        pair.session.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn servers_that_read_one_cache_file_each_take_their_share_for_one_replacement() {
        let pair = pair(true, |bytes, nodes| (bytes * 4, nodes * 4)).await;
        assert_eq!(pair.first.cache.key, pair.second.cache.key);

        pair.first
            .run(pair.session.peer(), None, &Arc::default())
            .await
            .unwrap();
        assert!(recorded(&pair.first));
        assert_eq!(pair.first.template.taken(), Some(pair.cost));
        assert_eq!(pair.second.template.taken(), Some(pair.cost));
        pair.session.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn a_shared_cache_file_is_not_replaced_when_one_of_its_servers_cannot_take_its_share() {
        // The file costs each of the two servers what it costs one; only one and a half fit.
        let pair = pair(true, |bytes, nodes| (bytes + bytes / 2, nodes * 4)).await;

        let error = pair
            .first
            .run(pair.session.peer(), None, &Arc::default())
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("left after the other servers' changed catalogs"),
            "{error:#}"
        );
        assert!(!recorded(&pair.first));
        // The share the first reader had already set aside went back with the refusal.
        assert_eq!(pair.first.template.taken(), None);
        assert_eq!(pair.second.template.taken(), None);
        pair.session.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn a_file_that_already_holds_the_fetched_catalog_leaves_the_reservations_alone() {
        let pair = pair(false, |bytes, nodes| (bytes * 4, nodes * 4)).await;
        let stopped = Arc::default();
        pair.first
            .run(pair.session.peer(), None, &stopped)
            .await
            .unwrap();
        // A smaller figure, as a rerun with other paging could produce.
        pair.first.template.reserve_growth(1, 1).unwrap().commit();

        pair.first
            .run(pair.session.peer(), None, &stopped)
            .await
            .unwrap();
        assert_eq!(pair.first.template.taken(), Some((1, 1)));
        pair.session.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn a_stopped_session_records_and_reserves_nothing() {
        let pair = pair(false, |bytes, nodes| (bytes * 4, nodes * 4)).await;
        let stopped = Arc::new(AtomicBool::new(true));

        pair.first
            .run(pair.session.peer(), None, &stopped)
            .await
            .unwrap();
        assert!(!recorded(&pair.first));
        assert_eq!(pair.first.template.taken(), None);

        stopped.store(false, Ordering::Release);
        pair.first
            .run(pair.session.peer(), None, &stopped)
            .await
            .unwrap();
        assert!(recorded(&pair.first));
        pair.session.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn a_stop_waits_for_a_cache_write_already_begun() {
        let dir = tempfile::tempdir().unwrap();
        let revalidation = fixture_revalidation(dir.path(), one_server());
        let session = revalidation.connector.open(None).await.unwrap();
        let live = Live::new(
            &revalidation.connector,
            session,
            Some(Arc::clone(&revalidation)),
            None,
        );

        let writing = revalidation.file.publishing.lock().await;
        let mut stop = live.stop();
        assert!(futures::FutureExt::now_or_never(stop.as_mut()).is_none());
        assert!(
            live.session.lock().unwrap().is_some(),
            "the session was stopped while a cache write was in flight"
        );
        drop(writing);
        stop.await.unwrap();
        assert!(live.session.lock().unwrap().is_none());
    }
}
