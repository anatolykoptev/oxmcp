// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rmcp::ClientHandler;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResult, ClientConfig, ClientJsonRpcMessage,
    ClientRequest, ContentBlock, CustomRequest, DiscoverResult, ErrorData, GetExtensions,
    JsonRpcError, ListResourcesRequest, ListToolsRequest, MetaObject, PaginatedRequestParams,
    ProtocolVersion, ReadResourceRequest, ReadResourceRequestParams, ReadResourceResult, RequestId,
    ResourceContents, ResourceUpdatedNotificationParam, ServerJsonRpcMessage, ServerNotification,
    ServerResult, SubscribeRequestParams, SubscriptionFilter, UnsubscribeRequestParams,
};
use rmcp::service::{
    ClientInitializeError, ClientLifecycleMode, NotificationContext, Peer, PeerRequestOptions,
    RequestHandle, RoleClient, RunningService, ServiceError, Subscription,
    serve_client_with_lifecycle_and_ct,
};
use rmcp::transport::{
    StreamableHttpClientTransport, Transport,
    streamable_http_client::StreamableHttpClientTransportConfig,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, oneshot};
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_util::sync::CancellationToken;

use crate::cache::{self, Cache, Data, FetchTime, ReadInterests};
use crate::catalog_budget::CatalogBudget;
use crate::catalog_result::{LIST_SKILLS, RAW_CATALOG, READ_DIRECTORY};
use crate::stdio::StdioTransport;
#[cfg(any(windows, target_os = "macos"))]
use crate::stdio::{RequestWrite, SkippedWrite};
use crate::tool_filter::ToolFilter;
use crate::tree::{
    DESCRIPTION, Entry, FRONTMATTER, Kind, MIME, NAME, Paths, Resource, Tree, add_resource,
    add_skill_file,
};
use crate::{NamingPolicy, ToolStatus, report};

const SKILLS: &str = "io.modelcontextprotocol/skills";
const WATCH_DEBOUNCE: Duration = Duration::from_millis(250);
const WATCH_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_MIME_XATTR_BYTES: usize = 64 * 1024;
const INLINE_RPC_ERROR_BYTES: usize = 4096;
const CANCEL_TIMEOUT: Duration = Duration::from_secs(2);
const DISCOVERY_GRACE: Duration = Duration::from_secs(30);
pub(crate) const TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) type Client = Peer<RoleClient>;
pub(crate) type Session = RunningService<RoleClient, Cache>;

/// The capability bits the catalog reads before fetching answers.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Capabilities {
    resources: bool,
    tools: bool,
    skills: Option<Map<String, Value>>,
}

/// One method's answers for one directory, exactly as the server sent them.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Page {
    method: String,
    directory: Option<String>,
    answers: Vec<Value>,
}

/// Everything a catalog build needs from the server. Applied state (a Tree,
/// tool filters, server URIs, arguments, `--resource` extras) is not recorded;
/// it is applied when a recording is replayed.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Recording {
    capabilities: Capabilities,
    pages: Vec<Page>,
}

/// The identity of a recording's contents.
pub(crate) type RecordingDigest = [u8; 32];

impl Recording {
    #[cfg(target_os = "macos")]
    pub(crate) fn initialize(&self) -> Option<Value> {
        self.pages
            .iter()
            .find(|p| p.method == "initialize")?
            .answers
            .first()
            .cloned()
    }

    /// Equal for recordings with the same entries, whatever order concurrent listings
    /// recorded their pages in and however the server cut them into pages: the pagination
    /// cursors are transport, not catalog.
    pub(crate) fn digest(&self) -> RecordingDigest {
        self.mounted_digest(false)
    }

    pub(crate) fn tools(&self) -> impl Iterator<Item = &Value> {
        self.pages
            .iter()
            .filter(|page| page.method == "tools/list")
            .flat_map(|page| &page.answers)
            .flat_map(|answer| answer["tools"].as_array().into_iter().flatten())
    }

    pub(crate) fn mounted_digest(&self, live_tools: bool) -> RecordingDigest {
        let mut pages: Vec<_> = self
            .pages
            .iter()
            .filter(|page| !live_tools || page.method != "tools/list")
            .map(|page| {
                let entries: Vec<&Value> = page
                    .answers
                    .iter()
                    .flat_map(|answer| match answer.as_object() {
                        Some(fields) => fields
                            .iter()
                            .filter(|(name, _)| *name != "nextCursor")
                            .flat_map(|(_, field)| match field {
                                Value::Array(items) => items.iter().collect(),
                                other => vec![other],
                            })
                            .collect(),
                        None => vec![answer],
                    })
                    .collect();
                (&page.method, &page.directory, entries)
            })
            .collect();
        pages.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        let bytes = serde_json::to_vec(&(&self.capabilities, pages))
            .expect("a recording of JSON values serializes");
        Sha256::digest(bytes).into()
    }
}

/// Where a catalog's answers come from: a live session recording each answer
/// as it fetches it, or a recording served without a server.
#[derive(Clone)]
pub(crate) struct Source {
    client: Option<Client>,
    recording: Arc<Mutex<Recording>>,
}

impl Source {
    pub(crate) fn live(client: Client) -> Result<Self> {
        let caps = &client
            .peer_info()
            .context("missing server capabilities")?
            .capabilities;
        Ok(Self {
            client: Some(client),
            recording: Arc::new(Mutex::new(Recording {
                capabilities: Capabilities {
                    resources: caps.resources.is_some(),
                    tools: caps.tools.is_some(),
                    skills: caps
                        .extensions
                        .as_ref()
                        .and_then(|extensions| extensions.get(SKILLS))
                        .cloned(),
                },
                pages: Vec::new(),
            })),
        })
    }

    pub(crate) fn replay(recording: Recording) -> Self {
        Self {
            client: None,
            recording: Arc::new(Mutex::new(recording)),
        }
    }

    pub(crate) fn into_recording(self) -> Recording {
        match Arc::try_unwrap(self.recording) {
            Ok(recording) => recording.into_inner().unwrap(),
            Err(shared) => shared.lock().unwrap().clone(),
        }
    }

    fn capabilities(&self) -> Capabilities {
        self.recording.lock().unwrap().capabilities.clone()
    }

    pub(crate) fn record(&self, method: &str, directory: Option<&str>, answers: Vec<Value>) {
        let mut recording = self.recording.lock().unwrap();
        match recording
            .pages
            .iter_mut()
            .find(|page| page.method == method && page.directory.as_deref() == directory)
        {
            Some(page) => page.answers = answers,
            None => recording.pages.push(Page {
                method: method.to_owned(),
                directory: directory.map(str::to_owned),
                answers,
            }),
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
struct AccountedStdio {
    transport: StdioTransport,
    shutdown: CancellationToken,
}

#[cfg(any(windows, target_os = "macos"))]
impl Transport<RoleClient> for AccountedStdio {
    type Error = std::io::Error;

    fn name() -> Cow<'static, str> {
        StdioTransport::name()
    }

    fn send(
        &mut self,
        message: ClientJsonRpcMessage,
    ) -> impl Future<Output = std::io::Result<()>> + Send + 'static {
        let reservation = match &message {
            ClientJsonRpcMessage::Request(request) => request
                .request
                .extensions()
                .get::<Arc<OwnedSemaphorePermit>>()
                .cloned(),
            _ => None,
        };
        let shutdown = self.shutdown.clone();
        let sent = (!shutdown.is_cancelled()).then(|| self.transport.send(message));
        async move {
            // Hold the reservation until the write finishes or shutdown discards it.
            let _reservation = reservation;
            let cancelled = || std::io::Error::from(std::io::ErrorKind::BrokenPipe);
            let Some(sent) = sent else {
                return Err(cancelled());
            };
            // Let rmcp finish draining when the server has stopped reading. The
            // transport's close then aborts the writer and reaps the process.
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => Err(cancelled()),
                result = sent => result,
            }
        }
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        self.transport.receive().await
    }

    async fn close(&mut self) -> std::io::Result<()> {
        self.transport.close().await
    }
}

impl ClientHandler for Cache {
    /// The version offered when a handshake falls back to `initialize`.
    fn get_info(&self) -> ClientConfig {
        let mut info = ClientConfig::default();
        info.protocol_version = self.offered_version();
        info
    }

    async fn on_resource_updated(
        &self,
        update: ResourceUpdatedNotificationParam,
        _: NotificationContext<RoleClient>,
    ) {
        self.invalidate(&update.uri);
    }

    async fn on_resource_list_changed(&self, _: NotificationContext<RoleClient>) {
        self.clear();
    }

    async fn on_tool_list_changed(&self, context: NotificationContext<RoleClient>) {
        if watches_tools(&context.peer) {
            self.tools_changed.notify_one();
        }
    }
}

pub(crate) fn watches_tools(client: &Client) -> bool {
    client.peer_info().is_some_and(|info| {
        info.capabilities
            .tools
            .as_ref()
            .is_some_and(|tools| tools.list_changed == Some(true))
    })
}

/// Follow resource changes and signal tool-list changes. The session owns the watcher handles.
pub(crate) fn watch_changes(service: &Session, live_tools: bool) -> Vec<AbortHandle> {
    let client = service.peer();
    let Some(info) = client.peer_info() else {
        return Vec::new();
    };
    let modern = info.protocol_version == ProtocolVersion::V_2026_07_28;
    let cache = service.service().clone();
    let mut watchers = Vec::new();
    if live_tools && modern && watches_tools(client) {
        let client = client.clone();
        let cache = cache.clone();
        watchers.push(
            tokio::spawn(async move {
                if watch_tools(client, cache).await.is_err() {
                    report(format_args!("tool-list subscription failed"));
                }
            })
            .abort_handle(),
        );
    }
    let Some(resources) = &info.capabilities.resources else {
        return watchers;
    };
    let client = client.clone();
    if modern {
        if resources.list_changed == Some(true) {
            let (keepalive, stop) = oneshot::channel();
            let client = client.clone();
            let cache = cache.clone();
            watchers.push(
                tokio::spawn(async move {
                    let _keepalive = keepalive;
                    watch_stream(client, cache, None, stop).await;
                })
                .abort_handle(),
            );
        }
        if resources.subscribe == Some(true) {
            let reads = cache.track_reads();
            watchers.push(tokio::spawn(watch_modern(client, cache, reads)).abort_handle());
        }
    } else if resources.subscribe == Some(true) {
        let reads = cache.track_reads();
        watchers.push(tokio::spawn(watch_legacy(client, cache, reads)).abort_handle());
    }
    watchers
}

async fn watch_tools(client: Client, cache: Cache) -> Result<()> {
    let mut filter = SubscriptionFilter::new();
    filter.tools_list_changed = Some(true);
    while !client.is_transport_closed() {
        let mut subscription = timeout(WATCH_TIMEOUT, client.listen(filter.clone())).await??;
        if subscription.acknowledged().tools_list_changed != Some(true) {
            timeout(WATCH_TIMEOUT, subscription.cancel()).await??;
            return Ok(());
        }
        // Reconcile changes between initial discovery and subscription acknowledgment.
        cache.tools_changed.notify_one();
        loop {
            match subscription.next().await {
                Ok(Some(ServerNotification::ToolListChangedNotification(_))) => {
                    cache.tools_changed.notify_one();
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    report(format_args!("tool-list subscription interrupted"));
                    break;
                }
            }
        }
        sleep(cache::TTL).await;
    }
    Ok(())
}

async fn recent_reads(client: &Client, reads: &mut ReadInterests) -> Option<VecDeque<Arc<str>>> {
    tokio::select! {
        changed = reads.changed() => {
            changed.ok()?;
            // Coalesce scans and bursts before opening or retiring subscriptions.
            sleep(WATCH_DEBOUNCE).await;
        }
        _ = sleep(cache::TTL) => {}
    }
    (!client.is_transport_closed()).then(|| reads.borrow_and_update().clone())
}

async fn watch_modern(client: Client, cache: Cache, mut reads: ReadInterests) {
    // One stream per hot URI lets other streams continue through a rotation.
    let mut active = HashMap::<Arc<str>, (oneshot::Sender<()>, JoinHandle<bool>)>::new();
    while let Some(wanted) = recent_reads(&client, &mut reads).await {
        let retired: Vec<_> = active
            .keys()
            .filter(|uri| !wanted.contains(uri))
            .cloned()
            .collect();
        for uri in retired {
            let (stop, task) = active.remove(&uri).unwrap();
            let _ = stop.send(());
            if !matches!(task.await, Ok(true)) {
                // The peer may still hold the old subscription. Stop admitting
                // new streams rather than letting its active set grow.
                return;
            }
        }
        for uri in wanted.into_iter().rev() {
            active.entry(uri.clone()).or_insert_with(|| {
                let (stop, stopped) = oneshot::channel();
                let task = tokio::spawn(watch_stream(
                    client.clone(),
                    cache.clone(),
                    Some(uri),
                    stopped,
                ));
                (stop, task)
            });
        }
    }
}

async fn cancel_watch(subscription: &mut Subscription) -> bool {
    matches!(
        timeout(WATCH_TIMEOUT, subscription.cancel()).await,
        Ok(Ok(()))
    )
}

async fn watch_stream(
    client: Client,
    cache: Cache,
    uri: Option<Arc<str>>,
    mut stop: oneshot::Receiver<()>,
) -> bool {
    let mut filter = SubscriptionFilter::new();
    if let Some(uri) = &uri {
        filter.resource_subscriptions = Some(vec![uri.to_string()]);
    } else {
        filter.resources_list_changed = Some(true);
    }
    let refresh = || match &uri {
        Some(uri) => cache.invalidate(uri),
        None => cache.clear(),
    };
    while !client.is_transport_closed() {
        match timeout(WATCH_TIMEOUT, client.listen(filter.clone())).await {
            Ok(Ok(mut subscription)) => {
                let acknowledged = subscription.acknowledged();
                let accepted = if uri.is_some() {
                    acknowledged
                        .resource_subscriptions
                        .as_ref()
                        .is_some_and(|uris| !uris.is_empty())
                } else {
                    acknowledged.resources_list_changed == Some(true)
                };
                if accepted {
                    // Invalidate reads that may have missed a notification during setup.
                    refresh();
                    let stopped = loop {
                        tokio::select! {
                            _ = &mut stop => break true,
                            event = subscription.next() => match event {
                                Ok(Some(ServerNotification::ResourceUpdatedNotification(update))) => {
                                    cache.invalidate(&update.params.uri);
                                }
                                Ok(Some(ServerNotification::ResourceListChangedNotification(_))) => {
                                    cache.clear();
                                }
                                Ok(Some(_)) => {}
                                Ok(None) => break false,
                                Err(error) => {
                                    report(format_args!("resource subscription: {error:#}"));
                                    break false;
                                }
                            }
                        }
                    };
                    if stopped {
                        let cancelled = cancel_watch(&mut subscription).await;
                        refresh();
                        return cancelled;
                    }
                    refresh();
                } else if !cancel_watch(&mut subscription).await {
                    return false;
                }
            }
            Ok(Err(error)) => report(format_args!("resource subscription: {error:#}")),
            Err(error) => {
                report(format_args!("resource subscription: {error:#}"));
                return false;
            }
        }
        tokio::select! {
            _ = &mut stop => return true,
            _ = sleep(cache::TTL) => {}
        }
    }
    true
}

#[allow(deprecated)]
async fn watch_legacy(client: Client, cache: Cache, mut reads: ReadInterests) {
    use rmcp::model::{SubscribeRequest, UnsubscribeRequest};

    let mut active = HashSet::<Arc<str>>::new();
    let mut retry_at = HashMap::<Arc<str>, Instant>::new();
    while let Some(wanted) = recent_reads(&client, &mut reads).await {
        retry_at.retain(|uri, _| wanted.contains(uri));
        let retired: Vec<_> = active
            .iter()
            .filter(|uri| !wanted.contains(uri))
            .cloned()
            .collect();
        for uri in retired {
            let unsubscribe =
                UnsubscribeRequest::new(UnsubscribeRequestParams::new(uri.to_string()));
            let result = request(
                &client,
                ClientRequest::UnsubscribeRequest(unsubscribe),
                WATCH_TIMEOUT,
                None,
            )
            .await
            .map_err(|error| error.source);
            cache.invalidate(&uri);
            if !matches!(result, Ok(ServerResult::EmptyResult(_))) {
                // Don't reuse a slot unless the server released it.
                report(format_args!("resource unsubscribe failed: {result:?}"));
                return;
            }
            active.remove(&uri);
        }
        for uri in wanted.into_iter().rev() {
            if active.contains(&uri) || retry_at.get(&uri).is_some_and(|at| *at > Instant::now()) {
                continue;
            }
            let subscribe = SubscribeRequest::new(SubscribeRequestParams::new(uri.to_string()));
            match request(
                &client,
                ClientRequest::SubscribeRequest(subscribe),
                WATCH_TIMEOUT,
                None,
            )
            .await
            .map_err(|error| error.source)
            {
                Ok(ServerResult::EmptyResult(_)) => {
                    cache.invalidate(&uri);
                    active.insert(uri);
                }
                Err(error @ ServiceError::Timeout { .. }) => {
                    // A timed-out request may have succeeded on the peer.
                    report(format_args!("resource subscription: {error:#}"));
                    return;
                }
                result => {
                    let error = result.err().unwrap_or(ServiceError::UnexpectedResponse);
                    report(format_args!("resource subscription: {error:#}"));
                    retry_at.insert(uri, Instant::now() + cache::TTL);
                }
            }
        }
    }
}

/// A started session and what can forbid an idle stop of the process behind it.
pub(crate) struct Connected {
    pub(crate) session: Session,
    pub(crate) guard: crate::stdio::IdleGuard,
    pub(crate) expired: Option<Arc<std::sync::atomic::AtomicBool>>,
}

#[derive(Default)]
pub(crate) struct TransportOptions {
    pub(crate) idle_stop: bool,
}

/// Connect to a URI or an explicitly supplied local stdio command.
pub(crate) async fn connect(
    uri: &str,
    command: &[OsString],
    auth: Option<crate::credential::Auth<'_>>,
    token_envs: &[String],
    ledger: Option<Arc<crate::credential::Ledger>>,
    options: TransportOptions,
) -> Result<Connected> {
    if uri == "stdio://" {
        let (exe, args) = command
            .split_first()
            .context("stdio:// requires -- PROGRAM [ARGS...]")?;
        #[cfg(windows)]
        let mut cmd = crate::stdio::windows::command(exe, args, token_envs)?;
        #[cfg(not(windows))]
        let mut cmd = {
            let mut cmd = tokio::process::Command::new(exe);
            cmd.args(args);
            cmd
        };
        // A sibling's startup failure can drop the handshake future.
        cmd.kill_on_drop(true);
        for name in crate::session::HIDDEN_TOKEN_ENVS {
            cmd.env_remove(name);
        }
        for name in token_envs {
            cmd.env_remove(name);
        }
        let transport = StdioTransport::spawn(cmd, options.idle_stop)?;
        let guard = transport.idle_guard();
        #[cfg(any(windows, target_os = "macos"))]
        let session = {
            let shutdown = CancellationToken::new();
            let transport = AccountedStdio {
                transport,
                shutdown: shutdown.clone(),
            };
            connect_with_shutdown(transport, true, shutdown).await?
        };
        #[cfg(not(any(windows, target_os = "macos")))]
        let session = connect_with_lifecycle(transport, true).await?;
        return Ok(Connected {
            session,
            guard,
            expired: None,
        });
    }
    ensure!(command.is_empty(), "-- PROGRAM is only valid for stdio://");
    let mut config = StreamableHttpClientTransportConfig::with_uri(uri.to_owned())
        // A legacy discovery rejection may carry a JSON-RPC error even without
        // a JSON content type. Allow the same bounded body as for a JSON reply.
        .max_error_response_size(crate::http::MAX_BODY);
    let token_source = match auth {
        Some(crate::credential::Auth::Static(token)) => {
            config = config.auth_header(token);
            None
        }
        #[cfg(unix)]
        Some(crate::credential::Auth::File(file)) => {
            Some(crate::credential::TokenSource::File(file))
        }
        Some(crate::credential::Auth::Command(command)) => {
            Some(crate::credential::TokenSource::Command(command))
        }
        None => None,
    };
    // A tool verified on this session must never be replayed on a new one.
    config.reinit_on_expired_session = false;
    let mut client = crate::http::BoundedHttpClient::new(uri, token_source)?.with_ledger(ledger);
    let expired = Some(client.track_expiry());
    let refused = client.refusal();
    let transport = StreamableHttpClientTransport::with_client(client, config);
    // The HTTP worker switches to legacy stream and session handling even when
    // initialize is rejected. Another discover cannot reset that worker state.
    let session = connect_with_lifecycle(transport, false)
        .await
        .map_err(|error| {
            if refused.load(std::sync::atomic::Ordering::Relaxed) {
                error.context(ConnectionRefused)
            } else {
                error
            }
        })?;
    Ok(Connected {
        session,
        guard: crate::stdio::IdleGuard::default(),
        expired,
    })
}

/// A connect that failed because nothing listens at the server's address.
#[derive(Debug)]
pub(crate) struct ConnectionRefused;

impl std::fmt::Display for ConnectionRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("connection refused")
    }
}

async fn connect_with_lifecycle<T: Transport<RoleClient> + 'static>(
    transport: T,
    allow_discover_retry: bool,
) -> Result<Session> {
    connect_with_shutdown(transport, allow_discover_retry, CancellationToken::new()).await
}

async fn connect_with_shutdown<T: Transport<RoleClient> + 'static>(
    transport: T,
    allow_discover_retry: bool,
    shutdown: CancellationToken,
) -> Result<Session> {
    let deadline = Instant::now() + TIMEOUT;
    let preferred_versions = vec![ProtocolVersion::V_2026_07_28];
    let mode = ClientLifecycleMode::Auto {
        preferred_versions: preferred_versions.clone(),
        legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
    };
    let (session, returned) = startup_attempt(
        transport,
        Cache::default(),
        mode,
        deadline,
        allow_discover_retry.then_some(deadline),
        None,
        shutdown.clone(),
    )
    .await;
    let Err(error) = session else {
        return session;
    };
    let Some((transport, replies)) = returned else {
        return Err(error);
    };
    let rejection = error
        .downcast_ref::<ClientInitializeError>()
        .map(|error| match error {
            ClientInitializeError::LegacyFallbackFailed { fallback, .. } => fallback,
            error => error,
        });
    // If Auto already offered the latest legacy version, only try again
    // when the late reply calls for a different, older version. Let rmcp
    // validate any reply that also advertises a preferred modern version.
    let listed = match rejection {
        Some(ClientInitializeError::NoCompatibleProtocolVersion {
            server_supported, ..
        }) => Some(server_supported),
        Some(ClientInitializeError::JsonRpcError(_)) if allow_discover_retry => replies
            .late_discover
            .as_ref()
            .and_then(|reply| reply.as_ref().ok())
            .map(|reply| &reply.supported_versions)
            .filter(|versions| {
                !versions.contains(&ProtocolVersion::LATEST_WITH_INITIALIZE)
                    && !preferred_versions.iter().any(|v| versions.contains(v))
            }),
        _ => None,
    };
    if let Some(server_supported) = listed
        && let Some(offer) = ProtocolVersion::KNOWN_VERSIONS
            .iter()
            .rev()
            .find(|version| version.has_initialize() && server_supported.contains(version))
    {
        let (session, returned) = startup_attempt(
            transport,
            Cache::offering(offer.clone()),
            ClientLifecycleMode::Initialize,
            deadline,
            None,
            None,
            shutdown,
        )
        .await;
        if let Some((transport, _)) = returned {
            close_failed_startup(transport, deadline).await;
        }
        return session.context("initialize after discovery listed only older protocol versions");
    }
    if allow_discover_retry
        && let Some(ClientInitializeError::JsonRpcError(rejection)) = rejection
        && let Some(Ok(discover)) = replies.late_discover
    {
        let mode = ClientLifecycleMode::Discover { preferred_versions };
        let (session, returned) = startup_attempt(
            transport,
            Cache::default(),
            mode,
            deadline,
            None,
            Some(discover),
            shutdown,
        )
        .await;
        if let Some((transport, _)) = returned {
            close_failed_startup(transport, deadline).await;
        }
        return session.with_context(|| {
            format!("validating late server/discover reply after initialize failed: {rejection}")
        });
    }
    close_failed_startup(transport, deadline).await;
    Err(match replies.late_discover {
        Some(Err(discover)) => error.context(format!("late server/discover failed: {discover}")),
        _ => match replies.initialize_error {
            Some((_, rejection)) => error.context(format!(
                "initialize failed while waiting for server/discover: {}",
                rejection.error
            )),
            None => error,
        },
    })
}

async fn close_failed_startup(mut transport: impl Transport<RoleClient>, deadline: Instant) {
    let close_deadline = deadline.min(Instant::now() + Duration::from_secs(3));
    let _ = timeout_at(close_deadline, transport.close()).await;
}

async fn startup_attempt<T: Transport<RoleClient> + 'static>(
    transport: T,
    cache: Cache,
    mode: ClientLifecycleMode,
    deadline: Instant,
    hold_deadline: Option<Instant>,
    replay: Option<DiscoverResult>,
    shutdown: CancellationToken,
) -> (Result<Session>, Option<(T, StartupReplies)>) {
    let (return_transport, mut returned) = oneshot::channel();
    let transport = StartupTransport {
        inner: Some(transport),
        return_transport: Some(return_transport),
        discover_id: None,
        initialize_id: None,
        hold_deadline,
        replay,
        local_reply: None,
        replies: StartupReplies::default(),
    };
    let session = match timeout_at(
        deadline,
        serve_client_with_lifecycle_and_ct(cache, transport, mode, shutdown),
    )
    .await
    {
        Ok(result) => result.map_err(Into::into),
        Err(error) => Err(error.into()),
    };
    let returned = returned.try_recv().ok();
    if let Some((_, replies)) = &returned
        && let Some(answered) = &replies.unsupported_version
    {
        let supported: Vec<_> = ProtocolVersion::KNOWN_VERSIONS
            .iter()
            .map(ProtocolVersion::as_str)
            .collect();
        let refusal = anyhow::anyhow!(
            "the server answered protocol version {}, which this client does not support (supported: {})",
            answered.as_str(),
            supported.join(", ")
        );
        return (Err(refusal), returned);
    }
    (session, returned)
}

#[derive(Default)]
struct StartupReplies {
    unsupported_version: Option<ProtocolVersion>,
    late_discover: Option<Result<DiscoverResult, ErrorData>>,
    initialize_error: Option<(Instant, JsonRpcError)>,
}

struct StartupTransport<T> {
    inner: Option<T>,
    return_transport: Option<oneshot::Sender<(T, StartupReplies)>>,
    discover_id: Option<RequestId>,
    initialize_id: Option<RequestId>,
    hold_deadline: Option<Instant>,
    replay: Option<DiscoverResult>,
    local_reply: Option<ServerJsonRpcMessage>,
    replies: StartupReplies,
}

impl<T> Drop for StartupTransport<T> {
    fn drop(&mut self) {
        // rmcp drops the transport on handshake failure without closing it.
        if let Some(sender) = self.return_transport.take() {
            let _ = sender.send((
                self.inner.take().unwrap(),
                std::mem::take(&mut self.replies),
            ));
        }
    }
}

/// True for 64 lowercase hexadecimal characters.
pub fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// Match a response ID using the same compatibility rule as the MCP transport.
pub fn matches_response_id(expected: &Value, received: &Value) -> bool {
    match (
        serde_json::from_value(expected.clone()),
        serde_json::from_value(received.clone()),
    ) {
        (Ok(a), Ok(b)) => matches_request_id(&a, &b),
        _ => false,
    }
}

fn matches_request_id(expected: &RequestId, received: &RequestId) -> bool {
    expected == received
        || matches!((expected, received),
        (RequestId::Number(n), RequestId::String(s))
        | (RequestId::String(s), RequestId::Number(n)) if s.parse::<i64>() == Ok(*n))
}

impl<T: Transport<RoleClient>> Transport<RoleClient> for StartupTransport<T> {
    type Error = T::Error;

    fn name() -> Cow<'static, str> {
        T::name()
    }

    fn send(
        &mut self,
        message: ClientJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let mut replayed = false;
        if let ClientJsonRpcMessage::Request(request) = &message {
            match &request.request {
                ClientRequest::DiscoverRequest(_) => {
                    if let Some(result) = self.replay.take() {
                        // Validate the late reply through rmcp without asking the server again.
                        self.local_reply = Some(ServerJsonRpcMessage::response(
                            ServerResult::DiscoverResult(result),
                            request.id.clone(),
                        ));
                        replayed = true;
                    } else {
                        self.discover_id = Some(request.id.clone());
                    }
                }
                ClientRequest::InitializeRequest(_) => {
                    self.initialize_id = Some(request.id.clone())
                }
                _ => {}
            }
        }
        let send = (!replayed).then(|| self.inner.as_mut().unwrap().send(message));
        async move {
            match send {
                Some(send) => send.await,
                None => Ok(()),
            }
        }
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        if let Some(reply) = self.local_reply.take() {
            return Some(reply);
        }
        loop {
            let receive = self.inner.as_mut().unwrap().receive();
            let message = match &self.replies.initialize_error {
                Some((deadline, _)) => timeout_at(*deadline, receive).await.ok().flatten(),
                None => receive.await,
            };
            let Some(message) = message else { break };
            // Before initialize, rmcp takes an error without an id as the discover reply.
            if self.initialize_id.is_none()
                && matches!(&message, ServerJsonRpcMessage::Error(error) if error.id.is_none())
            {
                self.discover_id = None;
            }
            let response_id = match &message {
                ServerJsonRpcMessage::Response(response) => Some(&response.id),
                ServerJsonRpcMessage::Error(error) => error.id.as_ref(),
                _ => None,
            };
            if let Some(id) = &self.discover_id
                && let Some(received) = response_id
                && matches_request_id(id, received)
            {
                self.discover_id = None;
                if self.initialize_id.is_some() {
                    self.replies.late_discover = match message {
                        ServerJsonRpcMessage::Response(response) => match response.result {
                            ServerResult::DiscoverResult(result) => Some(Ok(result)),
                            _ => None,
                        },
                        ServerJsonRpcMessage::Error(error) => Some(Err(error.error)),
                        _ => None,
                    };
                    if let Some((_, rejection)) = self.replies.initialize_error.take() {
                        return Some(ServerJsonRpcMessage::Error(rejection));
                    }
                    continue;
                }
            }
            // rmcp acknowledges initialize as soon as receive returns its reply.
            // Reject an unknown version before that notification can be sent.
            if let ServerJsonRpcMessage::Response(response) = &message
                && let Some(id) = &self.initialize_id
                && matches_request_id(id, &response.id)
                && let ServerResult::InitializeResult(info) = &response.result
            {
                self.initialize_id = None;
                if !ProtocolVersion::KNOWN_VERSIONS.contains(&info.protocol_version) {
                    self.replies.unsupported_version = Some(info.protocol_version.clone());
                    return None;
                }
            }
            // Concurrent servers can reject initialize before finishing discovery.
            // Delay that error so rmcp leaves the connection open for both replies.
            match (self.hold_deadline, message) {
                (Some(deadline), ServerJsonRpcMessage::Error(error))
                    if self.discover_id.is_some()
                        && self.initialize_id.as_ref().is_some_and(|id| {
                            error
                                .id
                                .as_ref()
                                .is_some_and(|received| matches_request_id(id, received))
                        }) =>
                {
                    // Store the deadline with the error so a cancelled receive cannot reset it.
                    self.replies.initialize_error.get_or_insert_with(|| {
                        (deadline.min(Instant::now() + DISCOVERY_GRACE), error)
                    });
                }
                (_, message) => return Some(message),
            }
        }
        self.replies
            .initialize_error
            .take()
            .map(|(_, error)| ServerJsonRpcMessage::Error(error))
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.as_mut().unwrap().close()
    }
}

fn admit_page(
    budget: &CatalogBudget,
    method: &str,
    admitted: usize,
    batch: &[Value],
    cursor: Option<&Value>,
) -> Result<Option<String>> {
    ensure!(
        admitted.saturating_add(batch.len()) <= 100_000,
        "{method} exceeds 100,000 entries"
    );
    let next = match cursor {
        Some(Value::String(cursor)) => Some(cursor.clone()),
        None | Some(Value::Null) => None,
        Some(_) => bail!("{method} returned a non-string nextCursor"),
    };
    budget
        .charge_page(batch, next.as_ref())
        .with_context(|| format!("admitting {method} page"))?;
    Ok(next)
}

pub(crate) async fn list(
    source: &Source,
    method: &str,
    field: &str,
    directory: Option<&str>,
    budget: &CatalogBudget,
) -> Result<Vec<Value>> {
    let Some(client) = &source.client else {
        return replay_list(source, method, field, directory, budget);
    };
    fetch_list(client, method, field, directory, budget, Some(source)).await
}

/// A live check consumes its pages once. Only discovery needs a second copy for replay.
pub(crate) async fn live_tools(client: &Client) -> Result<Vec<Value>> {
    client.peer_info().context("missing server capabilities")?;
    fetch_list(
        client,
        "tools/list",
        "tools",
        None,
        &CatalogBudget::default(),
        None,
    )
    .await
}

async fn fetch_list(
    client: &Client,
    method: &str,
    field: &str,
    directory: Option<&str>,
    budget: &CatalogBudget,
    record: Option<&Source>,
) -> Result<Vec<Value>> {
    let mut entries = Vec::new();
    let mut answers = Vec::new();
    let mut cursor = None;
    let mut seen = HashSet::new();
    loop {
        let first = cursor.is_none();
        let params = PaginatedRequestParams::default().with_cursor(cursor.take());
        let mut page = match method {
            "resources/list" => match client
                .send_request(ClientRequest::ListResourcesRequest(
                    ListResourcesRequest::with_param(params),
                ))
                .await
            {
                // Some template-only servers implement resources/read without an enumerable list.
                Err(rmcp::service::ServiceError::McpError(e))
                    if first && e.code == rmcp::model::ErrorCode::METHOD_NOT_FOUND =>
                {
                    if let Some(source) = record {
                        source.record(method, directory, Vec::new());
                    }
                    return Ok(entries);
                }
                result => serde_json::to_value(result?)?,
            },
            "tools/list" => {
                // Discovery takes one snapshot, so the SDK's list cache would
                // only keep a second copy of each page until its TTL expires.
                let request = ClientRequest::ListToolsRequest(ListToolsRequest::with_param(params));
                let ServerResult::ListToolsResult(result) = client.send_request(request).await?
                else {
                    bail!("expected a tools/list result")
                };
                serde_json::to_value(result)?
            }
            _ => {
                let mut params = serde_json::to_value(params)?;
                if let Some(uri) = directory {
                    params["uri"] = json!(uri);
                }
                let req = CustomRequest::new(method, Some(params));
                let ServerResult::CustomResult(mut result) = client
                    .send_request(ClientRequest::CustomRequest(req))
                    .await?
                else {
                    bail!("expected a {method} result");
                };
                result
                    .0
                    .get_mut(RAW_CATALOG)
                    .map(Value::take)
                    .context("missing catalog result")?
            }
        };
        let Some(Value::Array(mut batch)) = page.get_mut(field).map(Value::take) else {
            bail!("{method} omitted {field}");
        };
        let next = admit_page(
            budget,
            method,
            entries.len(),
            &batch,
            page.get("nextCursor"),
        )?;
        // Keep only what was admitted (entries and cursor), never page-level
        // metadata, so the retained copy stays inside the catalog budget.
        if record.is_some() {
            let mut admitted = serde_json::Map::new();
            admitted.insert(field.to_owned(), Value::Array(batch.clone()));
            if let Some(next) = &next {
                admitted.insert("nextCursor".to_owned(), Value::String(next.clone()));
            }
            answers.push(Value::Object(admitted));
        }
        entries.append(&mut batch);
        let Some(next) = next else {
            // A failed refresh must leave the last complete listing intact.
            if let Some(source) = record {
                source.record(method, directory, answers);
            }
            return Ok(entries);
        };
        ensure!(
            seen.len() < 4096 && seen.insert(next.clone()),
            "invalid pagination in {method}"
        );
        cursor = Some(next);
    }
}

fn replay_list(
    source: &Source,
    method: &str,
    field: &str,
    directory: Option<&str>,
    budget: &CatalogBudget,
) -> Result<Vec<Value>> {
    let answers = {
        let recording = source.recording.lock().unwrap();
        let Some(page) = recording
            .pages
            .iter()
            .find(|page| page.method == method && page.directory.as_deref() == directory)
        else {
            match directory {
                Some(directory) => bail!("recording lacks {method} for {directory}"),
                None => bail!("recording lacks {method}"),
            }
        };
        page.answers.clone()
    };
    let mut entries = Vec::new();
    for mut answer in answers {
        let Some(Value::Array(batch)) = answer.get_mut(field).map(Value::take) else {
            bail!("{method} omitted {field}");
        };
        admit_page(
            budget,
            method,
            entries.len(),
            &batch,
            answer.get("nextCursor"),
        )?;
        entries.extend(batch);
    }
    Ok(entries)
}

fn catalog_resource<'a>(paths: &'a Paths, uri: &str) -> Option<&'a Entry> {
    paths.get(&paths.resource_path(uri))
}

struct SkillFile<'a> {
    descriptor: &'a Value,
    integrity: Option<(&'a str, u64)>,
    frontmatter: Option<&'a Value>,
    dynamic: bool,
}

#[derive(Default)]
struct SkillManifests<'a> {
    files: HashMap<&'a str, SkillFile<'a>>,
    dynamic_roots: Vec<&'a str>,
    windows_roots: HashMap<&'a str, &'a str>,
}

impl<'a> SkillManifests<'a> {
    // Borrow the decoded catalog until projection. No URI, digest, or metadata
    // payload is copied while validating repeated declarations.
    fn register(
        &mut self,
        uri: &'a str,
        windows_root: Option<&'a str>,
        descriptor: &'a Value,
        integrity: Option<(&'a str, u64)>,
        budget: &CatalogBudget,
    ) -> Result<&mut SkillFile<'a>> {
        match self.files.entry(uri) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                budget.charge(2 * size_of::<(&str, SkillFile)>())?;
                if let Some(root) = windows_root {
                    budget.charge(2 * size_of::<(&str, &str)>())?;
                    self.windows_roots.insert(uri, root);
                }
                Ok(slot.insert(SkillFile {
                    descriptor,
                    integrity,
                    frontmatter: None,
                    dynamic: false,
                }))
            }
            std::collections::hash_map::Entry::Occupied(slot) => {
                let file = slot.into_mut();
                if let Some(integrity) = integrity {
                    ensure!(
                        file.integrity.is_none_or(|previous| previous == integrity),
                        "conflicting skill manifests for {uri}"
                    );
                    if file.integrity.is_none() {
                        file.descriptor = descriptor;
                        file.integrity = Some(integrity);
                    }
                }
                Ok(file)
            }
        }
    }

    fn collect(skills: &'a [Value], budget: &CatalogBudget, naming: NamingPolicy) -> Result<Self> {
        let mut result = Self::default();
        for skill in skills {
            let uri = skill["uri"].as_str().context("skill missing entry URI")?;
            let root = uri
                .strip_suffix("/SKILL.md")
                .context("skill entry must end in /SKILL.md")?;
            ensure!(
                root.contains(':') && !root.ends_with('/'),
                "invalid skill URI"
            );
            let windows_root = (naming == NamingPolicy::Windows).then_some(root);
            match skill.get("resources") {
                Some(Value::Array(files)) => {
                    let mut has_entry = false;
                    // Slicing the validated entry URI keeps its trailing slash
                    // in the prefix and distinguishes sibling skills.
                    let prefix = &uri[..root.len() + 1];
                    for file in files {
                        let file_uri = file["uri"]
                            .as_str()
                            .context("skill manifest missing file URI")?;
                        ensure!(file_uri.starts_with(prefix), "skill file outside {root}");
                        let digest = file["digest"].as_str().context("missing sha256 digest")?;
                        let hash = digest
                            .strip_prefix("sha256:")
                            .context("missing sha256 digest")?;
                        let size = file["size"].as_u64().context("missing skill file size")?;
                        ensure!(is_sha256_hex(hash), "invalid skill digest");
                        result.register(
                            file_uri,
                            windows_root,
                            file,
                            Some((digest, size)),
                            budget,
                        )?;
                        has_entry |= file_uri == uri;
                    }
                    ensure!(has_entry, "skill manifest omits {uri}");
                }
                Some(Value::String(mode)) if mode == "dynamic" => {
                    let file = result.register(uri, windows_root, &Value::Null, None, budget)?;
                    if !file.dynamic {
                        file.dynamic = true;
                        budget.charge(2 * size_of::<&str>())?;
                        result.dynamic_roots.push(root);
                    }
                }
                _ => bail!("invalid skill file manifest for {uri}"),
            }
            // Only the skill declaring this entry supplies its frontmatter.
            result.files.get_mut(uri).unwrap().frontmatter = Some(&skill["frontmatter"]);
        }
        Ok(result)
    }
}

fn project_skill_file(
    paths: &mut Paths,
    uri: &str,
    file: SkillFile<'_>,
    directory_entry: Option<Entry>,
    windows_root: Option<&str>,
) -> Result<()> {
    let catalog_entry = catalog_resource(paths, uri);
    let mut entry = match (directory_entry, catalog_entry) {
        (Some(mut listed), Some(existing)) => {
            for (key, bytes) in &existing.attrs {
                listed.attrs.entry(key).or_insert_with(|| bytes.clone());
            }
            listed
        }
        (Some(listed), None) => listed,
        (None, Some(existing)) => existing.clone(),
        (None, None) => Entry::resource(uri, file.descriptor),
    };
    // Directory listings and resource catalogs may omit the file's advertised
    // display metadata. A supporting declaration can supply the missing fields.
    for (field, attr) in [
        ("name", NAME),
        ("description", DESCRIPTION),
        ("mimeType", MIME),
    ] {
        if let Some(text) = file.descriptor[field].as_str() {
            entry
                .attrs
                .entry(attr)
                .or_insert_with(|| text.as_bytes().to_vec());
        }
    }
    if let Some((digest, size)) = file.integrity {
        entry
            .attrs
            .insert("user.mcp.digest", digest.as_bytes().to_vec());
        entry.size = size;
    }
    entry.kind = Kind::Resource(Resource {
        uri: uri.into(),
        digest: file.integrity.map(|(digest, _)| digest.to_owned()),
        expected_size: file.integrity.map(|(_, size)| size),
    });
    if let Some(frontmatter) = file.frontmatter {
        entry.attrs.insert(MIME, b"text/markdown".to_vec());
        entry
            .attrs
            .insert(FRONTMATTER, paths.json_bytes(frontmatter)?);
    }
    add_skill_file(paths, uri, entry, windows_root)
}

async fn add_skills(
    source: &Source,
    paths: &mut Paths,
    skills: &[Value],
    directory_read: bool,
) -> Result<()> {
    let mut manifests = SkillManifests::collect(skills, &paths.bytes, paths.naming())?;
    if directory_read {
        let mut listed = HashSet::new();
        for root in std::mem::take(&mut manifests.dynamic_roots) {
            read_skill_tree(source, paths, root, &mut listed, &mut manifests).await?;
        }
    }
    for (uri, file) in manifests.files {
        let windows_root = manifests.windows_roots.get(uri).copied();
        project_skill_file(paths, uri, file, None, windows_root)?;
    }
    Ok(())
}

async fn read_skill_tree(
    source: &Source,
    paths: &mut Paths,
    root: &str,
    listed: &mut HashSet<String>,
    manifests: &mut SkillManifests<'_>,
) -> Result<()> {
    const CONCURRENT_DIRECTORIES: usize = 8;
    let uri_storage = |uri: &str| size_of::<String>().saturating_add(uri.len());
    paths.bytes.charge(uri_storage(root).saturating_mul(2))?;
    let mut dirs = vec![root.to_owned()];
    let mut seen = HashSet::from([root.to_owned()]);
    while !dirs.is_empty() {
        let mut pending = tokio::task::JoinSet::new();
        while pending.len() < CONCURRENT_DIRECTORIES
            && let Some(dir) = dirs.pop()
        {
            // Overlapping dynamic roots may reach the same directory. Its
            // children and their manifests should be projected only once.
            if listed.contains(&dir) {
                continue;
            }
            paths.bytes.charge(uri_storage(&dir))?;
            listed.insert(dir.clone());
            let order = pending.len();
            let source = source.clone();
            let budget = paths.bytes.clone();
            pending.spawn(async move {
                let entries =
                    list(&source, READ_DIRECTORY, "resources", Some(&dir), &budget).await?;
                Ok::<_, anyhow::Error>((order, dir, entries))
            });
        }
        // Apply each batch in request order, independent of response order.
        let mut batch = [const { None }; CONCURRENT_DIRECTORIES];
        while let Some(result) = pending.join_next().await {
            let (order, dir, entries) = result??;
            batch[order] = Some((dir, entries));
        }
        for (dir, entries) in batch.into_iter().flatten() {
            let prefix = format!("{dir}/");
            for desc in entries {
                let uri = desc["uri"]
                    .as_str()
                    .context("directory child missing URI")?;
                let child = uri
                    .strip_prefix(&prefix)
                    .context("directory returned unrelated URI")?;
                ensure!(
                    !child.is_empty() && !child.contains('/'),
                    "expected a direct directory child"
                );
                ensure!(seen.len() <= 100_000, "oversized skill directory");
                if seen.contains(uri) {
                    continue;
                }
                paths.bytes.charge(uri_storage(uri))?;
                seen.insert(uri.to_owned());
                let entry = Entry::resource(uri, &desc);
                if matches!(entry.kind, Kind::Directory) {
                    paths.bytes.charge(uri_storage(uri))?;
                    dirs.push(uri.to_owned());
                }
                match manifests.files.remove(uri) {
                    Some(file) => {
                        let windows_root = manifests.windows_roots.remove(uri);
                        project_skill_file(paths, uri, file, Some(entry), windows_root)?;
                    }
                    None => add_skill_file(paths, uri, entry, Some(root))?,
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn selected_tool<'a>(entries: &'a [Value], name: &str) -> Result<Option<&'a Value>> {
    let mut found = None;
    for entry in entries {
        if entry["name"].as_str().context("missing tool name")? == name {
            ensure!(found.is_none(), "duplicate tool in live catalog");
            found = Some(entry);
        }
    }
    Ok(found)
}

/// Snapshot enumerable names and optionally include concrete URIs from resource templates.
pub(crate) async fn catalog(
    label: &str,
    source: &Source,
    extra: &[String],
    tool_filter: &ToolFilter,
    form: &crate::ToolForm,
    mut paths: Paths,
) -> Result<Tree> {
    let caps = source.capabilities();
    let skill_settings = caps.skills;
    let budget = &paths.bytes;
    let discover = |supported, method, field| async move {
        if supported {
            list(source, method, field, None, budget).await
        } else {
            Ok(Vec::new())
        }
    };
    let (resources, skills, tools) = tokio::try_join!(
        discover(caps.resources, "resources/list", "resources"),
        discover(skill_settings.is_some(), LIST_SKILLS, "skills"),
        discover(caps.tools, "tools/list", "tools"),
    )?;
    for uri in extra {
        add_resource(&mut paths, uri, Entry::resource(uri, &Value::Null))?;
    }
    for desc in resources {
        let uri = desc["uri"].as_str().context("resource missing URI")?;
        add_resource(&mut paths, uri, Entry::resource(uri, &desc))?;
    }
    let directory_read = skill_settings
        .as_ref()
        .and_then(|settings| settings.get("directoryRead")?.as_bool())
        == Some(true);
    add_skills(source, &mut paths, &skills, directory_read).await?;
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|desc| desc["name"].as_str())
        .collect();
    for pattern in tool_filter.unmatched_deny(&names) {
        crate::report(format_args!(
            "{label}: --deny-tool {pattern:?} matches no tool"
        ));
    }
    for desc in tools {
        let name = desc["name"].as_str().context("missing tool name")?;
        if tool_filter.includes(name, &desc) {
            paths.add_tool(name, &desc, form, tool_filter)?;
        }
    }
    Tree::build(paths)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DispatchEvidence {
    NotSent,
    Unknown,
}

/// Keep the original SDK error for session retirement and RPC error handling.
/// Delivery is determined at the request boundary, not by the error variant.
#[derive(Debug)]
pub(crate) struct InvocationError {
    pub(crate) source: ServiceError,
    dispatch: DispatchEvidence,
}

impl InvocationError {
    fn not_sent(source: ServiceError) -> Self {
        Self {
            source,
            dispatch: DispatchEvidence::NotSent,
        }
    }
}

// Only the queue and writer can prove non-delivery. In the absence of that
// evidence, keep the SDK error and assume the operation may have run.
impl From<ServiceError> for InvocationError {
    fn from(source: ServiceError) -> Self {
        Self {
            source,
            dispatch: DispatchEvidence::Unknown,
        }
    }
}

struct CancelRequest {
    handle: Option<RequestHandle<RoleClient>>,
    runtime: tokio::runtime::Handle,
    #[cfg(any(windows, target_os = "macos"))]
    write: RequestWrite,
}

impl CancelRequest {
    fn cancel(&mut self, reason: &'static str) -> DispatchEvidence {
        let Some(mut handle) = self.handle.take() else {
            // In pinned rmcp 3.12.1 with no_options(), the RequestHandle is
            // returned immediately after the cancellation-safe local mpsc send.
            // With no handle the request did not enter that queue.
            return DispatchEvidence::NotSent;
        };
        // Close before checking for a response so rmcp cannot deliver one
        // between this check and scheduling the cancellation.
        handle.rx.close();
        if handle.rx.try_recv().is_ok() {
            // A reply was discarded; the tool may have run.
            return DispatchEvidence::Unknown;
        }
        #[cfg(any(windows, target_os = "macos"))]
        let skipped = self.write.skip_if_unstarted();
        // A marker can still be Pending on HTTP, which does not enforce it.
        // Only an atomically skipped, admitted stdio write proves non-delivery.
        #[cfg(any(windows, target_os = "macos"))]
        let dispatch = if skipped && self.write.skipped_from_queue() {
            DispatchEvidence::NotSent
        } else {
            DispatchEvidence::Unknown
        };
        #[cfg(not(any(windows, target_os = "macos")))]
        let dispatch = DispatchEvidence::Unknown;
        // A stopped reader can hold the transport's write lock indefinitely.
        // Keep best-effort cancellation off the caller's deadline.
        self.runtime.spawn(async move {
            #[cfg(any(windows, target_os = "macos"))]
            if skipped {
                use rmcp::model::{CancelledNotification, CancelledNotificationParam};

                // Let rmcp remove its local responder. Stdio suppresses this
                // notification for unwritten requests. HTTP still sends it.
                let mut notification = CancelledNotification::new(CancelledNotificationParam::new(
                    Some(handle.id),
                    Some(reason.into()),
                ));
                notification.extensions.insert(SkippedWrite);
                let _ = timeout(
                    CANCEL_TIMEOUT,
                    handle.peer.send_notification(notification.into()),
                )
                .await;
                return;
            }
            let _ = timeout(CANCEL_TIMEOUT, handle.cancel(Some(reason.into()))).await;
        });
        dispatch
    }
}

impl Drop for CancelRequest {
    fn drop(&mut self) {
        self.cancel("request dropped");
    }
}

async fn request(
    client: &Client,
    request: ClientRequest,
    deadline: Duration,
    cancelled: Option<oneshot::Receiver<()>>,
) -> Result<ServerResult, InvocationError> {
    #[cfg(any(windows, target_os = "macos"))]
    let (request, write) = {
        let mut request = request;
        let write = RequestWrite::default();
        request.extensions_mut().insert(write.clone());
        (request, write)
    };
    let closed = async {
        match cancelled {
            Some(cancelled) => {
                let _ = cancelled.await;
            }
            None => std::future::pending().await,
        }
    };
    let mut pending = CancelRequest {
        handle: None,
        runtime: tokio::runtime::Handle::current(),
        #[cfg(any(windows, target_os = "macos"))]
        write,
    };
    let reply = async {
        let handle = pending.handle.insert(
            client
                .send_request_with_option(request, PeerRequestOptions::no_options())
                .await
                // This SDK call only enqueues; an error precedes successful
                // admission to the local queue. Once enqueued, neither an
                // SDK error nor a missing reply proves non-delivery.
                .map_err(InvocationError::not_sent)?,
        );
        (&mut handle.rx)
            .await
            .map_err(|_| ServiceError::TransportClosed)?
            .map_err(InvocationError::from)
    };
    let (reason, error) = tokio::select! {
        biased;
        _ = closed => ("tool handle closed", ServiceError::Cancelled { reason: Some("tool handle closed".into()) }),
        result = timeout(deadline, reply) => match result {
            Ok(result) => {
                pending.handle = None;
                return result;
            }
            Err(_) => ("request timeout", ServiceError::Timeout { timeout: deadline }),
        },
    };
    let dispatch = pending.cancel(reason);
    Err(InvocationError {
        source: error,
        dispatch,
    })
}

/// Return original bytes for a single resource, or lossless JSON for a multipart reply.
pub(crate) async fn read(
    client: &Client,
    resource: &Resource,
    request_timeout: Duration,
) -> Result<Data> {
    let fetched = FetchTime::now();
    // The mount owns the TTL and invalidation. Refilling from the SDK's separate
    // response cache would restart a TTL on bytes fetched before a write.
    let message = ClientRequest::ReadResourceRequest(ReadResourceRequest::new(
        ReadResourceRequestParams::new(resource.uri.as_str()),
    ));
    let ServerResult::ReadResourceResult(result) = request(client, message, request_timeout, None)
        .await
        .map_err(|error| error.source)?
    else {
        bail!("expected a resources/read result")
    };
    let resource = resource.clone();
    tokio::task::spawn_blocking(move || resource_data(result, &resource, fetched)).await?
}

fn resource_data(
    result: ReadResourceResult,
    resource: &Resource,
    fetched: FetchTime,
) -> Result<Data> {
    let ttl = if result
        .result_type
        .as_ref()
        .is_none_or(|kind| kind.is_complete())
    {
        result
            .ttl_ms
            .map(Duration::from_millis)
            .unwrap_or(cache::TTL)
    } else {
        Duration::ZERO
    };
    let mut contents = result.contents;
    let (bytes, mime) = if contents.len() == 1 {
        match contents.pop().unwrap() {
            ResourceContents::TextResourceContents {
                text, mime_type, ..
            } => (text.into_bytes(), mime_type),
            ResourceContents::BlobResourceContents {
                blob, mime_type, ..
            } => (STANDARD.decode(blob)?, mime_type),
            _ => bail!("unsupported resource content"),
        }
    } else {
        (
            serde_json::to_vec(&contents)?,
            Some("application/json".into()),
        )
    };
    if let Some(n) = resource.expected_size {
        ensure!(bytes.len() as u64 == n, "skill file size mismatch");
    }
    let digest = Sha256::digest(&bytes);
    if let Some(hash) = resource.digest.as_deref() {
        ensure!(
            format!("sha256:{digest:x}") == hash,
            "skill file digest mismatch"
        );
    }
    Ok(Data {
        bytes: bytes.into(),
        // A runtime MIME type becomes an extended attribute, which Linux limits to 64 KiB.
        mime: mime.filter(|value| value.len() <= MAX_MIME_XATTR_BYTES),
        ttl,
        digest: digest.into(),
        fetched,
    })
}

pub(crate) type WrittenToolOutput<W> = (W, serde_json::Result<ToolStatus>);

/// Serialize the selected tool payload for the mount.
pub(crate) async fn write_tool_output<W: Write + Send + 'static>(
    result: Result<CallToolResult, InvocationError>,
    mut writer: W,
) -> Result<WrittenToolOutput<W>, tokio::task::JoinError> {
    if let Err(error) = &result
        && inline_call_error(&error.source)
    {
        let status = write_invocation_error(&mut writer, error).map(|()| ToolStatus::Error);
        return Ok((writer, status));
    }
    tokio::task::spawn_blocking(move || {
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                let status =
                    write_invocation_error(&mut writer, &error).map(|()| ToolStatus::Error);
                return (writer, status);
            }
        };
        let status = if result.is_error == Some(true) {
            serde_json::to_writer(&mut writer, &result).map(|()| ToolStatus::Error)
        } else if let Some(value) = &result.structured_content {
            serde_json::to_writer(&mut writer, value).map(|()| ToolStatus::Json)
        } else if let [ContentBlock::Text(text)] = result.content.as_slice()
            && text.annotations.is_none()
        {
            serde_json::to_writer(&mut writer, &text.text).map(|()| ToolStatus::Text)
        } else {
            serde_json::to_writer(&mut writer, &result.content).map(|()| ToolStatus::Content)
        };
        (writer, status)
    })
    .await
}

fn inline_call_error(error: &ServiceError) -> bool {
    match error {
        ServiceError::TransportClosed
        | ServiceError::UnexpectedResponse
        | ServiceError::SubscriptionLagged { .. }
        | ServiceError::Timeout { .. }
        | ServiceError::InputRequiredRoundsExceeded { .. } => true,
        ServiceError::McpError(remote) => {
            remote.data.is_none() && remote.message.len() <= INLINE_RPC_ERROR_BYTES
        }
        ServiceError::Cancelled { reason } => reason
            .as_ref()
            .is_none_or(|reason| reason.len() <= INLINE_RPC_ERROR_BYTES),
        _ => false,
    }
}

fn write_invocation_error(writer: impl Write, failure: &InvocationError) -> serde_json::Result<()> {
    let error = &failure.source;
    if matches!(
        error,
        ServiceError::TransportClosed
            | ServiceError::TransportSend(_)
            | ServiceError::UnexpectedResponse
            | ServiceError::Timeout { .. }
            | ServiceError::Cancelled { .. }
    ) && !error.is_authorization_required()
        && error.auth_challenge().is_none()
    {
        match failure.dispatch {
            DispatchEvidence::NotSent => {
                write_call_error(writer, format_args!("{error}; tool request not sent"))
            }
            DispatchEvidence::Unknown => write_call_error(
                writer,
                format_args!("{error}; tool outcome unknown; verify the operation before retrying"),
            ),
        }
    } else {
        write_call_error(writer, error)
    }
}

pub(crate) fn write_call_error(
    writer: impl Write,
    error: impl std::fmt::Display,
) -> serde_json::Result<()> {
    serde_json::to_writer(writer, &json!({"error": {"message": error.to_string()}}))
}

pub(crate) async fn call_tool(
    client: &Client,
    name: &str,
    args: Map<String, Value>,
    request_timeout: Duration,
    cancelled: Option<oneshot::Receiver<()>>,
    reservation: Option<OwnedSemaphorePermit>,
) -> Result<CallToolResult, InvocationError> {
    let params = CallToolRequestParams::new(name.to_owned()).with_arguments(args);
    let mut message = ClientRequest::CallToolRequest(CallToolRequest::new(params));
    if let Some(reservation) = reservation {
        message.extensions_mut().insert(Arc::new(reservation));
    }
    let reply = request(client, message, request_timeout, cancelled).await?;
    match reply {
        ServerResult::CallToolResult(result) => Ok(result),
        ServerResult::EmptyResult(_) => Ok(CallToolResult::default()),
        // A contentless tool result with an explicit "complete" discriminator
        // also decodes as a task acknowledgement.
        ServerResult::TaskAckResult(ack) => Ok(CallToolResult::default().with_meta(ack.meta)),
        ServerResult::CustomResult(custom) => {
            if let Value::Object(mut fields) = custom.0
                && fields.len() == 1
                && let Some(Value::Object(meta)) = fields.remove("_meta")
            {
                return Ok(CallToolResult::default().with_meta(Some(MetaObject(meta))));
            }
            Err(ServiceError::UnexpectedResponse.into())
        }
        _ => Err(ServiceError::UnexpectedResponse.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::ROOT;
    use rmcp::model::ErrorCode;
    use rmcp::service::ClientServiceExt;
    use rmcp::transport::async_rw::AsyncRwTransport;
    use std::collections::BTreeMap;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufStream, DuplexStream, Lines};
    use tokio::process::{Child, ChildStdout, Command};

    async fn call_bytes(
        client: &Client,
        name: &str,
        deadline: Duration,
    ) -> WrittenToolOutput<Vec<u8>> {
        let result = call_tool(client, name, Map::new(), deadline, None, None).await;
        write_tool_output(result, Vec::new()).await.unwrap()
    }

    const UNKNOWN: &str = "tool outcome unknown; verify the operation before retrying";
    const NOT_SENT: &str = "tool request not sent";

    fn assert_call_error(
        (bytes, status): WrittenToolOutput<Vec<u8>>,
        cause: ServiceError,
        outcome: &str,
    ) {
        assert_eq!(status.unwrap(), ToolStatus::Error);
        let error: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(error["error"]["message"], format!("{cause}; {outcome}"));
    }

    fn server_command(mode: &str) -> Vec<OsString> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        vec![
            if cfg!(windows) { "python" } else { "python3" }.into(),
            root.join("../tests/mcp_server.py").into(),
            mode.into(),
        ]
    }

    fn startup_pair() -> (impl Transport<RoleClient>, BufStream<DuplexStream>) {
        let (client, server) = tokio::io::duplex(4096);
        let (read, write) = tokio::io::split(client);
        (AsyncRwTransport::new(read, write), BufStream::new(server))
    }

    async fn expect_request(server: &mut BufStream<DuplexStream>, method: &str) -> Value {
        let mut line = String::new();
        assert_ne!(
            server.read_line(&mut line).await.unwrap(),
            0,
            "missing {method}"
        );
        let message: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(message["method"], method);
        message["id"].clone()
    }

    async fn reply(server: &mut BufStream<DuplexStream>, id: Value, mut reply: Value) {
        reply["jsonrpc"] = json!("2.0");
        if !id.is_null() {
            reply["id"] = id;
        }
        server
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .unwrap();
        server.flush().await.unwrap();
    }

    async fn expect_disconnect(server: &mut BufStream<DuplexStream>) {
        let mut line = String::new();
        assert_eq!(
            server.read_line(&mut line).await.unwrap(),
            0,
            "unexpected {line}"
        );
    }

    fn discover_reply() -> Value {
        json!({"result": {
            "supportedVersions": ["2026-07-28"], "capabilities": {},
            "resultType": "complete", "ttlMs": 0, "cacheScope": "private",
            "instructions": "Original discovery instructions",
        }})
    }

    #[tokio::test]
    async fn contentless_tool_replies_produce_empty_json_arrays() {
        let (client, mut server) = startup_pair();
        let server = tokio::spawn(async move {
            let id = expect_request(&mut server, "server/discover").await;
            reply(&mut server, id, discover_reply()).await;
            for result in [
                json!({}),
                json!({"_meta": {"fixture": true}}),
                json!({"resultType": "complete"}),
                json!({"_meta": {"fixture": true}}),
                json!({"_meta": {}, "unknown": true}),
            ] {
                let id = expect_request(&mut server, "tools/call").await;
                reply(&mut server, id, json!({"result": result})).await;
            }
            expect_disconnect(&mut server).await;
        });
        let service = connect_with_lifecycle(client, true).await.unwrap();
        let client = service.peer();
        let deadline = crate::DEFAULT_REQUEST_TIMEOUT;
        for _ in 0..3 {
            let (bytes, status) = call_bytes(client, "tool", deadline).await;
            assert_eq!(status.unwrap(), ToolStatus::Content);
            assert_eq!(bytes, b"[]");
        }
        let meta = call_tool(client, "tool", Map::new(), deadline, None, None)
            .await
            .unwrap()
            .meta
            .unwrap();
        assert_eq!(meta.0.get("fixture"), Some(&Value::Bool(true)));
        assert_call_error(
            call_bytes(client, "tool", deadline).await,
            ServiceError::UnexpectedResponse,
            UNKNOWN,
        );
        service.cancel().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn task_lifecycle_negotiated_sdk_reply_can_be_polled() {
        use rmcp::model::{
            CallToolResponse, CancelTaskParams, ClientCapabilities, GetTaskParams,
            TASKS_EXTENSION_ID, TaskPayload,
        };

        struct TaskClient;

        impl ClientHandler for TaskClient {
            fn get_info(&self) -> ClientConfig {
                let mut info = ClientConfig::default();
                info.protocol_version = ProtocolVersion::V_2026_07_28;
                info.capabilities = serde_json::from_value::<ClientCapabilities>(json!({
                    "extensions": {(TASKS_EXTENSION_ID): {}}
                }))
                .unwrap();
                info
            }
        }

        let (transport, mut server) = startup_pair();
        let fixture = tokio::spawn(async move {
            let id = expect_request(&mut server, "server/discover").await;
            let mut discovery = discover_reply();
            discovery["result"]["capabilities"]["extensions"][TASKS_EXTENSION_ID] = json!({});
            reply(&mut server, id, discovery).await;

            let mut line = String::new();
            assert_ne!(server.read_line(&mut line).await.unwrap(), 0);
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "tools/call");
            assert_eq!(
                request["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"]
                    [TASKS_EXTENSION_ID],
                json!({})
            );
            let task = json!({
                "resultType": "task", "taskId": "fixture-job", "status": "working",
                "createdAt": "2026-12-30T00:00:00Z", "lastUpdatedAt": "2026-12-30T00:00:00Z",
                "ttlMs": 60000, "pollIntervalMs": 1
            });
            reply(&mut server, request["id"].clone(), json!({"result": task})).await;

            let id = expect_request(&mut server, "tasks/cancel").await;
            reply(
                &mut server,
                id,
                json!({"result": {"resultType": "complete"}}),
            )
            .await;
            let id = expect_request(&mut server, "tasks/get").await;
            let mut working = task.clone();
            working["resultType"] = json!("complete");
            reply(&mut server, id, json!({"result": working})).await;

            let id = expect_request(&mut server, "tasks/get").await;
            let mut completed = task;
            completed["resultType"] = json!("complete");
            completed["status"] = json!("completed");
            completed["result"] = json!({"content": [{"type": "text", "text": "fixture-result"}]});
            reply(&mut server, id, json!({"result": completed})).await;
            expect_disconnect(&mut server).await;
        });
        let service = TaskClient
            .serve_with_lifecycle(
                transport,
                ClientLifecycleMode::Discover {
                    preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                },
            )
            .await
            .unwrap();
        let client = service.peer();
        let response = client
            .call_tool_once(CallToolRequestParams::new("tool"))
            .await
            .unwrap();
        let CallToolResponse::Task(task) = response else {
            panic!("expected a task handle");
        };
        assert_eq!(task.task.task_id, "fixture-job");
        client
            .cancel_task(CancelTaskParams::new(&task.task.task_id))
            .await
            .unwrap();
        let working = client
            .get_task(GetTaskParams::new(&task.task.task_id))
            .await
            .unwrap();
        assert!(matches!(working.task.payload, TaskPayload::Working));
        let completed = client
            .get_task(GetTaskParams::new(&task.task.task_id))
            .await
            .unwrap();
        let TaskPayload::Completed { result } = completed.task.payload else {
            panic!("expected a completed task");
        };
        assert_eq!(
            result["content"],
            json!([{"type": "text", "text": "fixture-result"}])
        );
        service.cancel().await.unwrap();
        fixture.await.unwrap();
    }

    #[tokio::test]
    async fn task_lifecycle_unnegotiated_extension_is_not_silently_completed() {
        let (transport, mut server) = startup_pair();
        let fixture = tokio::spawn(async move {
            let id = expect_request(&mut server, "server/discover").await;
            let mut discovery = discover_reply();
            discovery["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/tasks"] =
                json!({});
            reply(&mut server, id, discovery).await;

            let mut line = String::new();
            assert_ne!(server.read_line(&mut line).await.unwrap(), 0);
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "tools/call");
            assert!(
                request["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"]
                    ["io.modelcontextprotocol/tasks"]
                    .is_null()
            );
            reply(
                &mut server,
                request["id"].clone(),
                json!({"error": {
                    "code": -32021,
                    "message": "Missing required client capability",
                    "data": {"requiredCapabilities": {
                        "extensions": {"io.modelcontextprotocol/tasks": {}}
                    }}
                }}),
            )
            .await;
            expect_disconnect(&mut server).await;
        });
        let service = connect_with_lifecycle(transport, true).await.unwrap();
        let (bytes, status) =
            call_bytes(service.peer(), "tool", crate::DEFAULT_REQUEST_TIMEOUT).await;
        assert_eq!(status.unwrap(), ToolStatus::Error);
        let error: Value = serde_json::from_slice(&bytes).unwrap();
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains("Missing required client capability"));
        assert!(!message.contains("outcome unknown"));
        service.cancel().await.unwrap();
        fixture.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn task_lifecycle_cancelled_before_queue_is_not_sent() {
        let (service, mut server) = initialized_pair().await;
        let (cancel, cancelled) = oneshot::channel();
        cancel.send(()).unwrap();
        let result = call_tool(
            service.peer(),
            "synthetic_write",
            Map::new(),
            crate::DEFAULT_REQUEST_TIMEOUT,
            Some(cancelled),
            None,
        )
        .await;
        assert_call_error(
            write_tool_output(result, Vec::new()).await.unwrap(),
            ServiceError::Cancelled {
                reason: Some("tool handle closed".into()),
            },
            NOT_SENT,
        );

        // A subsequent ping, not tools/call or a cancellation notification, is
        // the next wire message. The cancelled call never reached the peer.
        let (pong, ()) = tokio::join!(
            service.peer().send_request(ClientRequest::PingRequest(
                rmcp::model::PingRequest::default()
            )),
            async {
                let id = expect_request(&mut server, "ping").await;
                reply(&mut server, id, json!({"result": {}})).await;
            },
        );
        pong.unwrap();
        service.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn task_lifecycle_closed_queue_is_not_sent() {
        let (service, mut server) = initialized_pair().await;
        let client = service.peer().clone();
        service.cancel().await.unwrap();
        expect_disconnect(&mut server).await;
        assert_call_error(
            call_bytes(&client, "synthetic_write", crate::DEFAULT_REQUEST_TIMEOUT).await,
            ServiceError::TransportClosed,
            NOT_SENT,
        );
    }

    #[tokio::test]
    async fn task_lifecycle_auth_error_preserves_challenge() {
        use rmcp::transport::{
            DynamicTransportError,
            streamable_http_client::{AuthRequiredError, InsufficientScopeError},
        };

        let challenge = "Bearer realm=fixture";
        let required = DynamicTransportError::from_parts(
            "fixture",
            std::any::TypeId::of::<()>(),
            Box::new(AuthRequiredError::new(challenge.into())),
        );
        let forbidden = DynamicTransportError::from_parts(
            "fixture",
            std::any::TypeId::of::<()>(),
            Box::new(InsufficientScopeError::new(challenge.into(), None)),
        );
        let required = ServiceError::TransportSend(required);
        assert!(required.is_authorization_required());
        for error in [required, ServiceError::TransportSend(forbidden)] {
            assert_eq!(error.auth_challenge(), Some(challenge));
            let expected = error.to_string();
            let (bytes, status) = write_tool_output(Err(error.into()), Vec::new())
                .await
                .unwrap();
            assert_eq!(status.unwrap(), ToolStatus::Error);
            let output: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(output["error"]["message"], expected);
        }
    }

    #[tokio::test]
    async fn task_lifecycle_lost_response_reports_unknown_outcome() {
        let (transport, mut server) = startup_pair();
        let fixture = tokio::spawn(async move {
            let id = expect_request(&mut server, "server/discover").await;
            reply(&mut server, id, discover_reply()).await;
            expect_request(&mut server, "tools/call").await;
            drop(server);
        });
        let service = connect_with_lifecycle(transport, true).await.unwrap();
        let (bytes, status) = call_bytes(
            service.peer(),
            "synthetic_write",
            crate::DEFAULT_REQUEST_TIMEOUT,
        )
        .await;
        fixture.await.unwrap();
        assert_eq!(status.unwrap(), ToolStatus::Error);
        let error: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .ends_with(UNKNOWN),
            "{error}"
        );
    }

    #[tokio::test]
    async fn content_and_structured_arrays_with_equal_bytes_have_different_statuses() {
        let (client, mut server) = startup_pair();
        let block = json!({"type": "image", "mimeType": "image/png", "data": "AQI="});
        let server = {
            let block = block.clone();
            tokio::spawn(async move {
                let id = expect_request(&mut server, "server/discover").await;
                reply(&mut server, id, discover_reply()).await;
                for result in [
                    json!({"content": [block]}),
                    json!({"content": [], "structuredContent": [block]}),
                    json!({"content": [{"type": "text", "text": "t"}], "isError": true}),
                ] {
                    let id = expect_request(&mut server, "tools/call").await;
                    reply(&mut server, id, json!({"result": result})).await;
                }
                expect_disconnect(&mut server).await;
            })
        };
        let service = connect_with_lifecycle(client, true).await.unwrap();
        let client = service.peer();
        let deadline = crate::DEFAULT_REQUEST_TIMEOUT;
        let mut seen = Vec::new();
        for _ in 0..3 {
            let (bytes, status) = call_bytes(client, "tool", deadline).await;
            seen.push((bytes, status.unwrap()));
        }
        for (index, status) in [(0, ToolStatus::Content), (1, ToolStatus::Json)] {
            let printed: Value = serde_json::from_slice(&seen[index].0).unwrap();
            assert_eq!(printed, json!([block]));
            assert_eq!(seen[index].1, status);
        }
        assert_eq!(seen[2].1, ToolStatus::Error);
        service.cancel().await.unwrap();
        server.await.unwrap();
    }

    fn rpc_error(code: i32, message: &str) -> Value {
        json!({"error": {"code": code, "message": message}})
    }

    async fn reply_after_initialize(
        server: &mut BufStream<DuplexStream>,
        discovery: Value,
        initialize: Value,
        initialize_first: bool,
    ) {
        let discover = expect_request(server, "server/discover").await;
        // Withhold the reply until Auto actually times out and sends initialize.
        let init = expect_request(server, "initialize").await;
        let mut replies = [(discover, discovery), (init, initialize)];
        if initialize_first {
            replies.reverse();
        }
        for (id, message) in replies {
            reply(server, id, message).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn startup_reuses_late_modern_discovery_in_either_reply_order() {
        for (initialize_first, code) in [(false, -32022), (true, -32022), (false, -32601)] {
            let (client, mut server) = startup_pair();
            let server = tokio::spawn(async move {
                reply_after_initialize(
                    &mut server,
                    discover_reply(),
                    rpc_error(code, "initialize is not supported"),
                    initialize_first,
                )
                .await;
                // Any additional request, before or after startup, fails this assertion.
                expect_disconnect(&mut server).await;
            });
            let service = connect_with_lifecycle(client, true).await.unwrap();
            let info = service.peer().peer_info().unwrap();
            assert_eq!(info.protocol_version, ProtocolVersion::V_2026_07_28);
            assert_eq!(
                info.instructions.as_deref(),
                Some("Original discovery instructions")
            );
            service.cancel().await.unwrap();
            server.await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn startup_initializes_legacy_after_late_discovery_error() {
        let (client, mut server) = startup_pair();
        let server = tokio::spawn(async move {
            let discover = expect_request(&mut server, "server/discover").await;
            let init = expect_request(&mut server, "initialize").await;
            reply(
                &mut server,
                json!(discover.as_i64().unwrap().to_string()),
                rpc_error(-32601, "use initialize"),
            )
            .await;
            reply(
                &mut server,
                init,
                json!({"result": {
                    "protocolVersion": "2025-11-25", "capabilities": {},
                    "serverInfo": {"name": "fixture", "version": "1"},
                }}),
            )
            .await;
            expect_request(&mut server, "notifications/initialized").await;
            expect_disconnect(&mut server).await;
        });
        let service = connect_with_lifecycle(client, true).await.unwrap();
        assert_eq!(
            service.peer().peer_info().unwrap().protocol_version,
            ProtocolVersion::V_2025_11_25
        );
        service.cancel().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn startup_returns_fast_legacy_rejection_unchanged() {
        let (client, mut server) = startup_pair();
        let server = tokio::spawn(async move {
            let discover = expect_request(&mut server, "server/discover").await;
            reply(&mut server, discover, rpc_error(-32601, "use initialize")).await;
            let init = expect_request(&mut server, "initialize").await;
            reply(
                &mut server,
                init,
                rpc_error(-32022, "initialize is not supported"),
            )
            .await;
            expect_disconnect(&mut server).await;
        });
        let error = connect_with_lifecycle(client, true).await.unwrap_err();
        let Some(ClientInitializeError::LegacyFallbackFailed { fallback, .. }) =
            error.downcast_ref::<ClientInitializeError>()
        else {
            panic!("expected the original startup error, got {error:#}");
        };
        assert!(
            matches!(fallback.as_ref(), ClientInitializeError::JsonRpcError(error)
            if error.code == ErrorCode::UNSUPPORTED_PROTOCOL_VERSION && error.message == "initialize is not supported")
        );
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn startup_reports_late_discovery_error_without_retrying() {
        for initialize_first in [false, true] {
            let (client, mut server) = startup_pair();
            let server = tokio::spawn(async move {
                reply_after_initialize(
                    &mut server,
                    rpc_error(-32603, "No AWS credentials available"),
                    rpc_error(-32022, "initialize is not supported"),
                    initialize_first,
                )
                .await;
                expect_disconnect(&mut server).await;
            });
            assert_startup_error(client, "-32603: No AWS credentials available").await;
            server.await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn startup_reports_both_errors_when_discovery_validation_fails() {
        let (client, mut server) = startup_pair();
        let server = tokio::spawn(async move {
            let mut incompatible = discover_reply();
            incompatible["result"]["supportedVersions"] = json!(["2025-11-25"]);
            reply_after_initialize(
                &mut server,
                incompatible,
                rpc_error(-32022, "initialize is not supported"),
                false,
            )
            .await;
            expect_disconnect(&mut server).await;
        });
        assert_startup_error(client, "no compatible protocol version").await;
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn startup_returns_initialize_rejection_after_discovery_grace() {
        let (client, mut server) = startup_pair();
        let server = tokio::spawn(async move {
            expect_request(&mut server, "server/discover").await;
            let init = expect_request(&mut server, "initialize").await;
            reply(
                &mut server,
                init,
                rpc_error(-32603, "invalid configuration"),
            )
            .await;
            expect_disconnect(&mut server).await;
        });
        let start = Instant::now();
        let error = connect_with_lifecycle(client, true).await.unwrap_err();
        assert!(matches!(error.downcast_ref::<ClientInitializeError>(),
            Some(ClientInitializeError::JsonRpcError(error)) if error.message == "invalid configuration"));
        assert_eq!(start.elapsed(), Duration::from_secs(40));
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn startup_does_not_hold_rejection_after_discovery_error_without_id() {
        // Streamable HTTP never holds; stdio must not wait for an answered discover.
        for allow_discover_retry in [false, true] {
            let (client, mut server) = startup_pair();
            let server = tokio::spawn(async move {
                expect_request(&mut server, "server/discover").await;
                reply(
                    &mut server,
                    Value::Null,
                    rpc_error(-32601, "use initialize"),
                )
                .await;
                let init = expect_request(&mut server, "initialize").await;
                reply(
                    &mut server,
                    init,
                    rpc_error(-32603, "invalid configuration"),
                )
                .await;
                expect_disconnect(&mut server).await;
            });
            let start = Instant::now();
            let error = connect_with_lifecycle(client, allow_discover_retry)
                .await
                .unwrap_err();
            let Some(ClientInitializeError::LegacyFallbackFailed { fallback, .. }) =
                error.downcast_ref::<ClientInitializeError>()
            else {
                panic!("expected initialize rejection, got {error:#}");
            };
            assert!(
                matches!(fallback.as_ref(), ClientInitializeError::JsonRpcError(error)
                if error.message == "invalid configuration")
            );
            assert_eq!(start.elapsed(), Duration::ZERO);
            server.await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn discovery_listing_only_older_versions_falls_back_to_initialize() {
        for initialize_first in [None, Some(false), Some(true)] {
            check_older_versions(initialize_first).await;
        }
    }

    async fn check_older_versions(initialize_first: Option<bool>) {
        let (client, mut server) = startup_pair();
        let server = tokio::spawn(async move {
            let mut older = discover_reply();
            older["result"]["supportedVersions"] = json!(["2025-06-18"]);
            if let Some(first) = initialize_first {
                reply_after_initialize(
                    &mut server,
                    older,
                    rpc_error(-32022, "unsupported version"),
                    first,
                )
                .await;
            } else {
                let discover = expect_request(&mut server, "server/discover").await;
                reply(&mut server, discover, older).await;
            }
            let mut line = String::new();
            server.read_line(&mut line).await.unwrap();
            let init: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(init["method"], "initialize");
            assert_eq!(init["params"]["protocolVersion"], "2025-06-18");
            reply(
                &mut server,
                init["id"].clone(),
                json!({"result": {
                    "protocolVersion": "2025-06-18", "capabilities": {},
                    "serverInfo": {"name": "fixture", "version": "1"},
                }}),
            )
            .await;
            expect_request(&mut server, "notifications/initialized").await;
            expect_disconnect(&mut server).await;
        });
        let service = connect_with_lifecycle(client, true).await.unwrap();
        assert_eq!(
            service.peer().peer_info().unwrap().protocol_version,
            ProtocolVersion::V_2025_06_18
        );
        service.cancel().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_initialize_fallback_offers_the_newest_shared_version() {
        let (client, mut server) = startup_pair();
        let server = tokio::spawn(async move {
            let discover = expect_request(&mut server, "server/discover").await;
            let mut listed = discover_reply();
            listed["result"]["supportedVersions"] = json!(["2025-06-18", "2026-06-01"]);
            reply(&mut server, discover, listed).await;
            let mut line = String::new();
            server.read_line(&mut line).await.unwrap();
            let init: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(init["method"], "initialize");
            assert_eq!(init["params"]["protocolVersion"], "2025-06-18");
            reply(
                &mut server,
                init["id"].clone(),
                json!({"result": {
                    "protocolVersion": "2025-06-18", "capabilities": {},
                    "serverInfo": {"name": "fixture", "version": "1"},
                }}),
            )
            .await;
            expect_request(&mut server, "notifications/initialized").await;
            expect_disconnect(&mut server).await;
        });
        let service = connect_with_lifecycle(client, true).await.unwrap();
        assert_eq!(
            service.peer().peer_info().unwrap().protocol_version,
            ProtocolVersion::V_2025_06_18
        );
        service.cancel().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_answered_version_the_client_does_not_know_is_refused() {
        let (client, mut server) = startup_pair();
        let server = tokio::spawn(async move {
            let discover = expect_request(&mut server, "server/discover").await;
            reply(&mut server, discover, rpc_error(-32601, "use initialize")).await;
            let init = expect_request(&mut server, "initialize").await;
            reply(
                &mut server,
                init,
                json!({"result": {
                    "protocolVersion": "2030-01-01", "capabilities": {},
                    "serverInfo": {"name": "fixture", "version": "1"},
                }}),
            )
            .await;
            expect_disconnect(&mut server).await;
        });
        let error = connect_with_lifecycle(client, true).await.err().unwrap();
        assert_eq!(
            error.to_string(),
            "the server answered protocol version 2030-01-01, which this client does not support \
             (supported: 2024-11-05, 2025-03-26, 2025-06-18, 2025-11-25, 2026-07-28)"
        );
        server.await.unwrap();
    }

    async fn assert_startup_error(client: impl Transport<RoleClient> + 'static, expected: &str) {
        let error = connect_with_lifecycle(client, true).await.unwrap_err();
        let diagnostic = format!("{error:#}");
        assert!(
            diagnostic.contains("-32022: initialize is not supported"),
            "{diagnostic}"
        );
        assert!(diagnostic.contains(expected), "{diagnostic}");
    }

    #[tokio::test]
    async fn skills_discovery_rejects_a_non_string_continuation() {
        let command = server_command("--invalid-skills-cursor");
        let service = connect("stdio://", &command, None, &[], None, Default::default())
            .await
            .unwrap()
            .session;
        let source = Source::live(service.peer().clone()).unwrap();
        let error = list(
            &source,
            LIST_SKILLS,
            "skills",
            None,
            &CatalogBudget::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "skills/list returned a non-string nextCursor"
        );
        service.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn a_recording_replays_only_the_last_complete_listing() {
        async fn read(source: &Source) -> Result<Vec<Value>> {
            list(
                source,
                "tools/list",
                "tools",
                None,
                &CatalogBudget::default(),
            )
            .await
        }
        let (client, mut server) = startup_pair();
        let server = tokio::spawn(async move {
            let id = expect_request(&mut server, "server/discover").await;
            reply(&mut server, id, discover_reply()).await;
            let tool = |name| json!({"name": name, "inputSchema": {"type": "object"}});
            for response in [
                json!({"result": {"tools": [tool("old")]}}),
                json!({"result": {"tools": [tool("first")], "nextCursor": "next"}}),
                json!({"result": {"tools": [tool("second")]}}),
                json!({"result": {"tools": [tool("partial")], "nextCursor": "more"}}),
                rpc_error(-32603, "listing interrupted"),
            ] {
                let id = expect_request(&mut server, "tools/list").await;
                reply(&mut server, id, response).await;
            }
            expect_disconnect(&mut server).await;
        });
        let service = connect_with_lifecycle(client, true).await.unwrap();
        let source = Source::live(service.peer().clone()).unwrap();
        assert_eq!(read(&source).await.unwrap()[0]["name"], "old");
        let complete = read(&source).await.unwrap();
        assert_eq!(complete.len(), 2);
        assert_eq!(complete[0]["name"], "first");
        assert_eq!(complete[1]["name"], "second");
        let error = read(&source).await.unwrap_err();
        assert!(error.to_string().contains("listing interrupted"));
        let replay = Source::replay(source.into_recording());
        assert_eq!(read(&replay).await.unwrap(), complete);
        service.cancel().await.unwrap();
        server.await.unwrap();
    }

    // Mutation: delete the non-string arm of admit_page and this test goes red
    // by assertion, because the page is accepted.
    #[tokio::test]
    async fn live_and_replayed_listings_refuse_the_same_pages_with_the_same_text() {
        let command = server_command("--invalid-skills-cursor");
        let service = connect("stdio://", &command, None, &[], None, Default::default())
            .await
            .unwrap()
            .session;
        let source = Source::live(service.peer().clone()).unwrap();
        let live = list(
            &source,
            LIST_SKILLS,
            "skills",
            None,
            &CatalogBudget::default(),
        )
        .await
        .err();
        service.cancel().await.unwrap();

        let replay = list(
            &Source::replay(Recording {
                capabilities: Capabilities {
                    resources: false,
                    tools: false,
                    skills: None,
                },
                pages: vec![Page {
                    method: LIST_SKILLS.to_owned(),
                    directory: None,
                    answers: vec![json!({
                        "skills": [{"uri": "skill://org/demo/ref"}],
                        "nextCursor": 2,
                    })],
                }],
            }),
            LIST_SKILLS,
            "skills",
            None,
            &CatalogBudget::default(),
        )
        .await
        .err();

        assert!(
            live.is_some() && replay.is_some(),
            "a non-string nextCursor must be refused by both paths"
        );
        assert_eq!(
            live.unwrap().to_string(),
            "skills/list returned a non-string nextCursor"
        );
        assert_eq!(
            replay.unwrap().to_string(),
            "skills/list returned a non-string nextCursor"
        );

        // The fixture server never answers a page this large, so the over-cap
        // page is refused by the shared admission itself on the live side.
        let batch: Vec<Value> = (0..=100_000).map(|name| json!({"name": name})).collect();
        let direct = admit_page(&CatalogBudget::default(), LIST_SKILLS, 0, &batch, None).err();
        let over_cap = list(
            &Source::replay(Recording {
                capabilities: Capabilities {
                    resources: false,
                    tools: false,
                    skills: None,
                },
                pages: vec![Page {
                    method: LIST_SKILLS.to_owned(),
                    directory: None,
                    answers: vec![json!({"skills": batch})],
                }],
            }),
            LIST_SKILLS,
            "skills",
            None,
            &CatalogBudget::default(),
        )
        .await
        .err();

        assert!(
            direct.is_some() && over_cap.is_some(),
            "a page past 100,000 entries must be refused"
        );
        assert_eq!(
            direct.unwrap().to_string(),
            "skills/list exceeds 100,000 entries"
        );
        assert_eq!(
            over_cap.unwrap().to_string(),
            "skills/list exceeds 100,000 entries"
        );
    }

    #[tokio::test]
    async fn paginated_discovery_admits_entries_and_cursor_together() {
        let command = server_command("--modern");
        let service = connect("stdio://", &command, None, &[], None, Default::default())
            .await
            .unwrap()
            .session;
        let servers = Paths::for_mount(2, true).unwrap();
        let initial = servers[1].bytes.remaining();
        let source = Source::live(service.peer().clone()).unwrap();
        let entries = list(
            &source,
            "resources/list",
            "resources",
            None,
            &servers[0].bytes,
        )
        .await
        .unwrap();
        let charged = initial - servers[1].bytes.remaining();

        // The normal fixture returns two resource pages with one continuation.
        let only_entries = CatalogBudget::with_limit(charged);
        only_entries.charge_page(&entries, None).unwrap();
        assert!(only_entries.remaining() > 0);

        let short = CatalogBudget::with_limit(charged - 1);
        let error = list(&source, "resources/list", "resources", None, &short)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("catalog exceeds mount byte limit"));
        service.cancel().await.unwrap();
    }

    async fn http_fixture(args: &[&str]) -> (Child, Lines<BufReader<ChildStdout>>, String) {
        let command = server_command("--http");
        let mut spawn = Command::new(&command[0]);
        #[cfg(windows)]
        spawn.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        let mut server = spawn
            .args(&command[1..])
            .args(args)
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
        let port: u16 = timeout(Duration::from_secs(10), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("HTTP fixture exited before reporting its port")
            .parse()
            .unwrap();
        (server, lines, format!("http://127.0.0.1:{port}/mcp"))
    }

    #[tokio::test]
    async fn credential_rotation_retries_tool_post_and_session_delete_once() {
        let dir = tempfile::tempdir().unwrap();
        let helper_token = dir.path().join("helper-token");
        let server_token = dir.path().join("server-token");
        let auth_log = dir.path().join("auth-log");
        let call_log = dir.path().join("call-log");
        let set_tokens = |token| {
            std::fs::write(&helper_token, token).unwrap();
            std::fs::write(&server_token, token).unwrap();
        };
        let helper = crate::helper_process::python_helper(
            dir.path(),
            concat!(
                "from pathlib import Path\n",
                "directory = Path(__file__).parent\n",
                "with (directory / 'helper-log').open('a') as log:\n",
                "    print('run', file=log)\n",
                "print((directory / 'helper-token').read_text())\n",
            ),
        );
        set_tokens("initial");
        let (_server, _lines, endpoint) = http_fixture(&[
            "--http-json",
            "--require-token-file",
            server_token.to_str().unwrap(),
            "--auth-log",
            auth_log.to_str().unwrap(),
            "--call-log",
            call_log.to_str().unwrap(),
        ])
        .await;
        let args = [
            endpoint.into(),
            "unused-mount".into(),
            "--bearer-token-command".into(),
            helper.into(),
        ];
        let (_, servers, _, _) = crate::parse_mount(&args).unwrap();
        let (vfs, sessions) =
            crate::Vfs::connect(servers, crate::MountOptions::posix("oxmcp-tool"), None)
                .await
                .unwrap();
        let view = vfs.view();
        let tools = vfs.lookup(&view, ROOT, "tools".as_ref()).unwrap().ino;
        let tool = vfs.lookup(&view, tools, "do_stuff".as_ref()).unwrap().ino;
        let fh = vfs.open(&view, tool).await.unwrap().fh;
        assert_eq!(
            vfs.invoke(&view, tool, fh, Map::new())
                .await
                .unwrap()
                .status,
            ToolStatus::Json
        );

        set_tokens("rotated");
        assert_eq!(
            vfs.invoke(&view, tool, fh, Map::new())
                .await
                .unwrap()
                .status,
            ToolStatus::Json
        );
        std::fs::write(&server_token, "always-rejected").unwrap();
        assert_eq!(
            vfs.invoke(&view, tool, fh, Map::new())
                .await
                .unwrap()
                .status,
            ToolStatus::Error
        );
        assert_eq!(
            std::fs::read_to_string(call_log)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["do_stuff", "do_stuff"]
        );
        vfs.release(tool, fh);

        set_tokens("closing");
        sessions.shutdown().await.unwrap();
        assert_eq!(
            std::fs::read_to_string(auth_log)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["POST", "POST", "POST", "DELETE"]
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("helper-log"))
                .unwrap()
                .lines()
                .count(),
            4
        );
    }

    #[tokio::test]
    async fn credential_rotation_retries_get_even_without_an_auth_challenge() {
        use rmcp::transport::streamable_http_client::{StreamableHttpClient, StreamableHttpError};

        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        let auth_log = dir.path().join("auth-log");
        let helper = crate::helper_process::python_helper(
            dir.path(),
            "from pathlib import Path\nprint(Path(__file__).with_name('token').read_text())\n",
        );
        std::fs::write(&token, "initial").unwrap();
        let (_server, _lines, endpoint) = http_fixture(&[
            "--require-token-file",
            token.to_str().unwrap(),
            "--auth-log",
            auth_log.to_str().unwrap(),
        ])
        .await;
        let client = crate::http::BoundedHttpClient::new(
            &endpoint,
            Some(crate::credential::TokenSource::Command(
                crate::credential::TokenCommand::new(helper, Arc::default()),
            )),
        )
        .unwrap();
        let endpoint: Arc<str> = endpoint.into();
        for expected in ["initial", "rotated"] {
            std::fs::write(&token, expected).unwrap();
            let result = client
                .get_stream(
                    endpoint.clone(),
                    Some("fixture".into()),
                    None,
                    None,
                    Default::default(),
                )
                .await;
            assert!(matches!(
                result,
                Err(StreamableHttpError::ServerDoesNotSupportSse)
            ));
        }
        assert_eq!(
            std::fs::read_to_string(auth_log)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["GET"]
        );
    }

    #[tokio::test]
    async fn changed_definition_blocks_a_second_call_on_the_same_connection() {
        for (policy, read_only, change) in [
            (false, false, "--changed-input"),
            (false, true, "--writable-lookup"),
            (true, false, "--changed-input"),
            (true, false, "--changed-description"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let calls = dir.path().join("calls");
            let marker = dir.path().join("writable");
            let mut args: Vec<OsString> = Vec::new();
            if policy {
                let allow = crate::helper_process::python_helper(
                    dir.path(),
                    "import sys\nsys.stdin.readline()\n",
                );
                args.extend(["--policy-command".into(), allow.into()]);
            }
            args.extend(["stdio://".into(), "unused-mount".into()]);
            if read_only {
                args.push("--read-only-tools".into());
            }
            args.push("--".into());
            args.extend(server_command(change));
            args.extend([
                marker.clone().into(),
                "--call-log".into(),
                calls.clone().into(),
            ]);
            let (_, servers, _, _) = crate::parse_mount(&args).unwrap();
            let (vfs, sessions) =
                crate::Vfs::connect(servers, crate::MountOptions::posix("oxmcp-tool"), None)
                    .await
                    .unwrap();
            let view = vfs.view();
            let tools = vfs.lookup(&view, ROOT, "tools".as_ref()).unwrap().ino;
            let ino = vfs.lookup(&view, tools, "lookup".as_ref()).unwrap().ino;
            let fh = vfs.open(&view, ino).await.unwrap().fh;
            let first = vfs.invoke(&view, ino, fh, Map::new()).await.unwrap();
            assert_eq!(first.status, ToolStatus::Json);
            std::fs::write(&marker, "").unwrap();
            let second = vfs.invoke(&view, ino, fh, Map::new()).await.unwrap();
            assert_eq!(
                second.status,
                ToolStatus::Error,
                "policy={policy} read_only={read_only}"
            );
            let body: Value = serde_json::from_slice(&second.bytes).unwrap();
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("definition changed")
            );
            assert_eq!(std::fs::read_to_string(&calls).unwrap(), "lookup\n");
            let status = String::from_utf8(vfs.status_bytes()).unwrap();
            let reason = if change == "--changed-description" {
                "lookup: tool definition changed (description)."
            } else {
                "lookup: tool definition changed."
            };
            assert!(status.contains(reason), "{status}");
            sessions.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn policy_checks_the_supplied_call_and_kills_abandoned_processes() {
        let dir = tempfile::tempdir().unwrap();
        let call_log = dir.path().join("calls");
        let policy = crate::helper_process::python_helper(
            dir.path(),
            r#"
import json, subprocess, sys, time
from pathlib import Path

root = Path(__file__).parent

def wait_for_release(stem):
    stem.with_suffix('.started').touch()
    end = time.monotonic() + 5
    while time.monotonic() < end:
        if stem.with_suffix('.release').exists():
            stem.with_suffix('.survived').touch()
            return
        time.sleep(.02)

if len(sys.argv) > 1:
    wait_for_release(root / sys.argv[1])
    sys.exit(0)

call = json.load(sys.stdin)
(root / 'input').write_text(json.dumps(call))
mode = call['arguments']['foo']
if mode == 2:
    print('no\x07 consent\nsecond line')
    sys.exit(3)
if mode >= 3:
    if sys.platform.startswith('linux'):
        wait_for_release(root / str(mode))
    else:
        subprocess.run([sys.executable, __file__, str(mode)], check=True)
"#,
        );
        let mut args = vec![
            "--policy-command".into(),
            policy.into(),
            "unused-mount".into(),
            "--server".into(),
            "fixture".into(),
            "stdio://".into(),
            "--command".into(),
        ];
        args.extend(server_command("--call-log"));
        args.push(call_log.clone().into());
        let (_, servers, _, _) = crate::parse_mount(&args).unwrap();
        let (vfs, sessions) =
            crate::Vfs::connect(servers, crate::MountOptions::posix("oxmcp-tool"), None)
                .await
                .unwrap();
        let view = vfs.view();
        let server = vfs.lookup(&view, ROOT, "fixture".as_ref()).unwrap().ino;
        let tools = vfs.lookup(&view, server, "tools".as_ref()).unwrap().ino;
        let ino = vfs.lookup(&view, tools, "do_stuff".as_ref()).unwrap().ino;
        let fh = vfs.open(&view, ino).await.unwrap().fh;
        let arguments = |mode: i32| Map::from_iter([("foo".into(), mode.into())]);
        let allowed = vfs.invoke(&view, ino, fh, arguments(1)).await.unwrap();
        assert_eq!(allowed.status, ToolStatus::Json);
        let input: Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("input")).unwrap()).unwrap();
        let digest = vfs
            .getxattr(&view, ino, "user.mcp.definition_sha256".as_ref())
            .unwrap();
        assert_eq!(digest.len(), 64);
        assert_eq!(
            input,
            json!({
                "version": 1, "event": "tools/call", "server": "fixture",
                "tool": "do_stuff", "arguments": {"foo": 1},
                "definition_sha256": std::str::from_utf8(&digest).unwrap()
            })
        );
        let denied = vfs.invoke(&view, ino, fh, arguments(2)).await.unwrap();
        assert_eq!(denied.status, ToolStatus::Error);
        assert_eq!(
            denied.bytes,
            br#"{"error":{"message":"denied by policy: no consent"}}"#
        );

        for mode in [3, 4] {
            let (cancel, cancelled) = oneshot::channel();
            let call = {
                let vfs = vfs.clone();
                let view = view.clone();
                tokio::spawn(async move {
                    if mode == 3 {
                        vfs.invoke_cancellable(&view, ino, fh, arguments(mode), cancelled)
                            .await
                    } else {
                        vfs.invoke(&view, ino, fh, arguments(mode)).await
                    }
                })
            };
            timeout(Duration::from_secs(3), async {
                while !dir.path().join(format!("{mode}.started")).exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            if mode == 3 {
                cancel.send(()).unwrap();
                let output = call.await.unwrap().unwrap();
                assert_eq!(output.status, ToolStatus::Error);
                assert_eq!(
                    output.bytes,
                    br#"{"error":{"message":"tool handle closed"}}"#
                );
            } else {
                call.abort();
                assert!(matches!(call.await, Err(error) if error.is_cancelled()));
            }
            std::fs::write(dir.path().join(format!("{mode}.release")), []).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!dir.path().join("3.survived").exists());
        assert!(!dir.path().join("4.survived").exists());
        assert_eq!(
            std::fs::read_to_string(call_log)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["do_stuff"]
        );
        vfs.release(ino, fh);
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_server_answering_an_older_protocol_version_is_mounted() {
        for ceiling in ["2025-11-25", "2025-06-18"] {
            let (_server, _lines, uri) = http_fixture(&[
                "--discover-supports",
                ceiling,
                "--protocol-ceiling",
                ceiling,
            ])
            .await;
            let service = connect(&uri, &[], None, &[], None, Default::default())
                .await
                .unwrap()
                .session;
            let info = service.peer().peer_info().unwrap();
            assert_eq!(info.protocol_version.as_str(), ceiling);
            service.cancel().await.unwrap();
        }
        for ceiling in ["2025-11-25", "2025-06-18"] {
            let mut command = server_command("--modern");
            command.extend(
                [
                    "--discover-supports",
                    ceiling,
                    "--protocol-ceiling",
                    ceiling,
                ]
                .map(Into::into),
            );
            let service = connect("stdio://", &command, None, &[], None, Default::default())
                .await
                .unwrap()
                .session;
            let info = service.peer().peer_info().unwrap();
            assert_eq!(info.protocol_version.as_str(), ceiling);
            service.cancel().await.unwrap();
        }
    }

    #[test]
    fn streamable_http_session() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (_server, _lines, uri) = http_fixture(&[]).await;
            let service = connect(&uri, &[], None, &[], None, Default::default())
                .await
                .unwrap()
                .session;
            let source = Source::live(service.peer().clone()).unwrap();
            let tree = catalog(
                "fixture",
                &source,
                &[],
                &ToolFilter::default(),
                &crate::ToolForm::bash("oxmcp-tool"),
                Paths::default(),
            )
            .await
            .unwrap();
            assert!(tree.node(ROOT).unwrap().child("tools").is_some());
            let (bytes, status) =
                call_bytes(service.peer(), "do_stuff", crate::DEFAULT_REQUEST_TIMEOUT).await;
            assert_eq!(status.unwrap(), ToolStatus::Json);
            assert_eq!(bytes, b"{}");
            service.cancel().await.unwrap();
        });
    }

    #[tokio::test]
    async fn catalog_accepts_skills_extension_without_settings() {
        let command = server_command("--empty-skills-extension");
        let service = connect("stdio://", &command, None, &[], None, Default::default())
            .await
            .unwrap()
            .session;
        let source = Source::live(service.peer().clone()).unwrap();
        let tree = catalog(
            "fixture",
            &source,
            &[],
            &ToolFilter::default(),
            &crate::ToolForm::bash("oxmcp-tool"),
            Paths::default(),
        )
        .await
        .unwrap();
        assert!(tree.node(ROOT).unwrap().child("skills").is_some());
        service.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn catalog_filters_tools_by_advertised_name_and_read_only_hint() {
        let command = server_command("--modern");
        let service = connect("stdio://", &command, None, &[], None, Default::default())
            .await
            .unwrap()
            .session;
        for (allow, deny, read_only, expected) in [
            (
                &["bad/*", "look??"][..],
                &[][..],
                false,
                &["bad%2Ftool", "lookup"][..],
            ),
            (
                &[],
                &["do_stuff"],
                false,
                &["bad%2Ftool", "fail", "lookup", "result_format", "rpc_error"],
            ),
            (&["r*"], &["rpc_*"], false, &["result_format"]),
            (&[], &["r*"], true, &["fail", "lookup"]),
        ] {
            let filter = ToolFilter {
                allow: allow.iter().map(|pattern| (*pattern).to_owned()).collect(),
                deny: deny.iter().map(|pattern| (*pattern).to_owned()).collect(),
                read_only,
            };
            let tree = catalog(
                "fixture",
                &Source::live(service.peer().clone()).unwrap(),
                &[],
                &filter,
                &crate::ToolForm::bash("oxmcp-tool"),
                Paths::default(),
            )
            .await
            .unwrap();
            let root = tree.node(ROOT).unwrap();
            assert!(root.child("resources").is_some());
            assert!(root.child("skills").is_some());
            let tools = tree.node(root.child("tools").unwrap()).unwrap();
            let names: Vec<_> = tools
                .children
                .iter()
                .map(|(name, _)| name.as_str())
                .collect();
            assert_eq!(names, expected);
        }
        service.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn catalog_extensions_preserve_metadata_over_stdio() {
        let command = server_command("--extension-meta");
        let service = connect("stdio://", &command, None, &[], None, Default::default())
            .await
            .unwrap()
            .session;
        check_extension_discovery(service).await;
    }

    #[tokio::test]
    async fn catalog_extensions_preserve_metadata_over_streamable_http() {
        for args in [
            &["--extension-meta"][..],
            &["--extension-meta", "--http-json"],
            &["--extension-meta", "--resume-extension"],
        ] {
            let (_server, _lines, uri) = http_fixture(args).await;
            let service = connect(&uri, &[], None, &[], None, Default::default())
                .await
                .unwrap()
                .session;
            check_extension_discovery(service).await;
        }
    }

    async fn check_extension_discovery(service: Session) {
        let source = Source::live(service.peer().clone()).unwrap();
        let tree = catalog(
            "fixture",
            &source,
            &[],
            &ToolFilter::default(),
            &crate::ToolForm::bash("oxmcp-tool"),
            Paths::default(),
        )
        .await
        .unwrap();
        let skill_file = |parts: &[&str]| {
            parts.iter().fold(tree.node(ROOT).unwrap(), |node, part| {
                tree.node(node.child(part).unwrap()).unwrap()
            })
        };
        let skill = skill_file(&["skills", "org", "demo", "SKILL.md"]);
        let frontmatter: Value = serde_json::from_slice(&skill.entry.attrs[FRONTMATTER]).unwrap();
        assert_eq!(frontmatter["name"], "demo");
        assert_eq!(frontmatter["description"], "Fixture skill");
        assert_eq!(
            skill_file(&["skills", "live", "refs", "today"]).entry.attrs[MIME],
            b"text/plain"
        );
        // The first page resembles a standard ListResourcesResult, which would drop
        // the extension's descriptor fields. The second has a nameless directory.
        let directory = list(
            &source,
            "resources/directory/read",
            "resources",
            Some("skill://live"),
            &CatalogBudget::default(),
        )
        .await
        .unwrap();
        assert_eq!(directory.len(), 2);
        let digest = format!("sha256:{:x}", Sha256::digest(b"skill://live/SKILL.md\n"));
        assert_eq!(directory[0]["digest"], digest);
        assert_eq!(directory[1]["uri"], "skill://live/refs");
        service.cancel().await.unwrap();
    }

    type Listing = Vec<(String, u64, BTreeMap<&'static str, Vec<u8>>)>;

    fn catalog_listing(tree: &Tree) -> Listing {
        fn walk(tree: &Tree, ino: u64, path: &str, listing: &mut Listing) {
            for (name, child) in &tree.node(ino).unwrap().children {
                let node = tree.node(*child).unwrap();
                let path = if path.is_empty() {
                    name.clone()
                } else {
                    format!("{path}/{name}")
                };
                listing.push((path.clone(), node.entry.size, node.entry.attrs.clone()));
                if matches!(node.entry.kind, Kind::Directory) {
                    walk(tree, *child, &path, listing);
                }
            }
        }
        let mut listing = Vec::new();
        walk(tree, ROOT, "", &mut listing);
        listing
    }

    #[tokio::test]
    async fn a_replayed_recording_builds_the_same_catalog() {
        let command = server_command("--modern");
        let service = connect("stdio://", &command, None, &[], None, Default::default())
            .await
            .unwrap()
            .session;
        let source = Source::live(service.peer().clone()).unwrap();
        let form = crate::ToolForm::bash("oxmcp-tool");
        let live = catalog(
            "fixture",
            &source,
            &[],
            &ToolFilter::default(),
            &form,
            Paths::default(),
        )
        .await
        .unwrap();
        let snapshot = source.clone().into_recording();
        let pages = source.recording.lock().unwrap().pages.as_ptr();
        let finished = source.into_recording();
        assert!(!finished.pages.is_empty());
        assert_eq!(finished.pages.as_ptr(), pages);
        assert!(finished == snapshot);
        let json = serde_json::to_value(finished).unwrap();
        let recording: Recording = serde_json::from_value(json).unwrap();
        let replay = catalog(
            "fixture",
            &Source::replay(recording),
            &[],
            &ToolFilter::default(),
            &form,
            Paths::default(),
        )
        .await
        .unwrap();
        assert_eq!(catalog_listing(&live), catalog_listing(&replay));
        service.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn a_replayed_page_over_the_budget_is_refused() {
        let recording = Recording {
            capabilities: Capabilities {
                resources: false,
                tools: true,
                skills: None,
            },
            pages: vec![Page {
                method: "tools/list".to_owned(),
                directory: None,
                answers: vec![json!({"tools": [{"name": "echo"}]})],
            }],
        };
        let error = list(
            &Source::replay(recording),
            "tools/list",
            "tools",
            None,
            &CatalogBudget::with_limit(1),
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("admitting tools/list page"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn a_replay_missing_a_directory_listing_names_the_directory() {
        let command = server_command("--modern");
        let service = connect("stdio://", &command, None, &[], None, Default::default())
            .await
            .unwrap()
            .session;
        let source = Source::live(service.peer().clone()).unwrap();
        catalog(
            "fixture",
            &source,
            &[],
            &ToolFilter::default(),
            &crate::ToolForm::bash("oxmcp-tool"),
            Paths::default(),
        )
        .await
        .unwrap();
        let mut recording = source.into_recording();
        recording
            .pages
            .retain(|page| page.directory.as_deref() != Some("skill://live"));
        let error = catalog(
            "fixture",
            &Source::replay(recording),
            &[],
            &ToolFilter::default(),
            &crate::ToolForm::bash("oxmcp-tool"),
            Paths::default(),
        )
        .await
        .err()
        .unwrap();
        let error = format!("{error:#}");
        assert!(error.contains(READ_DIRECTORY), "{error}");
        assert!(error.contains("skill://live"), "{error}");
        service.cancel().await.unwrap();
    }

    #[test]
    fn streamable_http_timeout_releases_the_post_slot() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (_server, mut lines, uri) = http_fixture(&["--stall-post"]).await;
            let config = StreamableHttpClientTransportConfig::with_uri(uri.clone())
                .max_concurrent_requests(1)
                .reinit_on_expired_session(false);
            let transport = StreamableHttpClientTransport::with_client(
                crate::http::BoundedHttpClient::new(&uri, None).unwrap(),
                config,
            );
            let service = Cache::default()
                .serve_with_lifecycle(transport, ClientLifecycleMode::Initialize)
                .await
                .unwrap();
            let client = service.peer();
            let deadline = Duration::from_secs(1);
            let stalled = timeout(Duration::from_secs(10), lines.next_line());
            let (result, marker) = tokio::join!(
                call_tool(client, "do_stuff", Map::new(), deadline, None, None),
                stalled
            );
            assert_eq!(marker.unwrap().unwrap().as_deref(), Some("stalled"));
            assert_call_error(
                write_tool_output(result, Vec::new()).await.unwrap(),
                ServiceError::Timeout { timeout: deadline },
                UNKNOWN,
            );

            // The fixture is still holding the first POST before its headers.
            let (bytes, status) =
                call_bytes(client, "lookup", crate::DEFAULT_REQUEST_TIMEOUT).await;
            assert_eq!(status.unwrap(), ToolStatus::Json);
            assert_eq!(bytes, b"{}");
            service.cancel().await.unwrap();
        });
    }

    #[tokio::test]
    async fn resource_reads_use_the_supplied_deadline() {
        let (_server, mut lines, uri) = http_fixture(&["--stall-resource-post"]).await;
        let service = connect(&uri, &[], None, &[], None, Default::default())
            .await
            .unwrap()
            .session;
        let resource = Resource {
            uri: "test://fixture/resource".into(),
            digest: None,
            expected_size: None,
        };
        let deadline = Duration::from_secs(1);
        let (result, marker) = tokio::join!(
            read(service.peer(), &resource, deadline),
            timeout(Duration::from_secs(10), lines.next_line()),
        );
        assert_eq!(marker.unwrap().unwrap().as_deref(), Some("stalled"));
        let error = result.expect_err("expected the resource read to time out");
        assert!(
            matches!(error.downcast_ref::<ServiceError>(), Some(ServiceError::Timeout { timeout }) if *timeout == deadline)
        );
        service.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn cancelling_a_running_tool_notifies_the_stdio_server() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("requests");
        let mut command = server_command("--modern");
        command.extend([
            "--hold-tool".into(),
            directory.path().into(),
            "--request-log".into(),
            log.clone().into(),
        ]);
        let service = connect("stdio://", &command, None, &[], None, Default::default())
            .await
            .unwrap()
            .session;
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        let invocation = call_tool(
            service.peer(),
            "do_stuff",
            Map::new(),
            crate::DEFAULT_REQUEST_TIMEOUT,
            Some(cancelled),
            None,
        );
        let send_cancel = async {
            while !directory.path().join("started").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            cancel.send(()).unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(3), async {
            tokio::join!(invocation, send_cancel)
        })
        .await
        .unwrap();
        assert_call_error(
            write_tool_output(result, Vec::new()).await.unwrap(),
            ServiceError::Cancelled {
                reason: Some("tool handle closed".into()),
            },
            UNKNOWN,
        );
        timeout(Duration::from_secs(3), async {
            loop {
                if std::fs::read_to_string(&log)
                    .unwrap()
                    .lines()
                    .any(|method| method == "notifications/cancelled")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        service.cancel().await.unwrap();
    }

    async fn initialized_pair() -> (Session, BufStream<DuplexStream>) {
        let (transport, mut server) = startup_pair();
        let (service, ()) = tokio::join!(
            Cache::default().serve_with_lifecycle(transport, ClientLifecycleMode::Initialize),
            async {
                let id = expect_request(&mut server, "initialize").await;
                reply(
                    &mut server,
                    id,
                    json!({"result": {
                        "protocolVersion": "2025-11-25", "capabilities": {},
                        "serverInfo": {"name": "fixture", "version": "1"},
                    }}),
                )
                .await;
                expect_request(&mut server, "notifications/initialized").await;
            },
        );
        (service.unwrap(), server)
    }

    #[tokio::test(start_paused = true)]
    async fn completed_request_does_not_send_cancellation() {
        let (service, mut server) = initialized_pair().await;
        let handle = service
            .peer()
            .send_request_with_option(
                ClientRequest::PingRequest(rmcp::model::PingRequest::default()),
                PeerRequestOptions::no_options(),
            )
            .await
            .unwrap();
        let id = expect_request(&mut server, "ping").await;
        reply(&mut server, id, json!({"result": {}})).await;
        timeout(Duration::from_secs(3), async {
            while handle.rx.is_empty() {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        CancelRequest {
            handle: Some(handle),
            runtime: tokio::runtime::Handle::current(),
            #[cfg(any(windows, target_os = "macos"))]
            write: RequestWrite::default(),
        }
        .cancel("request dropped");
        let mut line = String::new();
        assert!(
            timeout(Duration::from_secs(1), server.read_line(&mut line))
                .await
                .is_err(),
            "unexpected message: {line}"
        );
        service.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn cancellation_closes_the_receiver_before_its_background_task_runs() {
        let (service, mut server) = initialized_pair().await;
        let ping = || ClientRequest::PingRequest(rmcp::model::PingRequest::default());
        let mut handle = service
            .peer()
            .send_request_with_option(ping(), PeerRequestOptions::no_options())
            .await
            .unwrap();
        let id = expect_request(&mut server, "ping").await;
        let (response, receiver) = oneshot::channel();
        let original = std::mem::replace(&mut handle.rx, receiver);
        CancelRequest {
            handle: Some(handle),
            runtime: tokio::runtime::Handle::current(),
            #[cfg(any(windows, target_os = "macos"))]
            write: RequestWrite::default(),
        }
        .cancel("request dropped");
        assert!(response.is_closed());
        drop(original);

        timeout(Duration::from_secs(3), async {
            reply(&mut server, id, json!({"result": {}})).await;
            expect_request(&mut server, "notifications/cancelled").await;
            let (result, ()) = tokio::join!(service.peer().send_request(ping()), async {
                let id = expect_request(&mut server, "ping").await;
                reply(&mut server, id, json!({"result": {}})).await;
            });
            result.unwrap();
        })
        .await
        .unwrap();
        service.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn dropping_an_inflight_read_notifies_the_server() {
        let (service, mut server) = initialized_pair().await;
        let resource = Resource {
            uri: "test://fixture/resource".into(),
            digest: None,
            expected_size: None,
        };
        let mut read = Box::pin(read(
            service.peer(),
            &resource,
            crate::DEFAULT_REQUEST_TIMEOUT,
        ));
        timeout(Duration::from_secs(3), async {
            let id = tokio::select! {
                result = &mut read => panic!("read completed: {result:?}"),
                id = expect_request(&mut server, "resources/read") => id,
            };
            drop(read);
            let mut line = String::new();
            assert_ne!(server.read_line(&mut line).await.unwrap(), 0);
            let notification: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(notification["method"], "notifications/cancelled");
            assert_eq!(notification["params"]["requestId"], id);
        })
        .await
        .unwrap();
        service.cancel().await.unwrap();
    }

    #[test]
    fn unbounded_tool_errors_use_the_blocking_pool() {
        let transport = rmcp::transport::DynamicTransportError::from_parts(
            "test",
            std::any::TypeId::of::<()>(),
            Box::new(std::io::Error::other("x".repeat(256 * 1024))),
        );
        assert!(!inline_call_error(&ServiceError::TransportSend(transport)));
        assert!(!inline_call_error(&ServiceError::Cancelled {
            reason: Some("x".repeat(INLINE_RPC_ERROR_BYTES + 1)),
        }));
        assert!(inline_call_error(&ServiceError::TransportClosed));
    }

    #[test]
    fn invoke_timeout_does_not_wait_for_the_blocking_pool() {
        use std::ffi::OsStr;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (_server, _lines, endpoint) = http_fixture(&["--stall-post"]).await;
            let args = [OsString::from(endpoint), OsString::from("unused-mount")];
            let (_, servers, _, _) = crate::parse_mount(&args).unwrap();
            let mut options = crate::MountOptions::posix("oxmcp-tool");
            options.request_timeout = Duration::from_millis(250);
            let (vfs, sessions) = crate::Vfs::connect(servers, options, None).await.unwrap();
            let view = vfs.view();
            let tools = vfs.lookup(&view, ROOT, OsStr::new("tools")).unwrap().ino;
            let tool = vfs
                .lookup(&view, tools, OsStr::new("do_stuff"))
                .unwrap()
                .ino;
            let opened = vfs.open(&view, tool).await.unwrap();
            let (start, started) = oneshot::channel();
            let (release, blocked) = oneshot::channel::<()>();
            let worker = tokio::task::spawn_blocking(move || {
                start.send(()).unwrap();
                let _ = blocked.blocking_recv();
            });
            timeout(Duration::from_secs(3), started)
                .await
                .unwrap()
                .unwrap();
            let (_cancel, cancelled) = oneshot::channel();
            let result = timeout(
                Duration::from_secs(1),
                vfs.invoke_cancellable(&view, tool, opened.fh, Map::new(), cancelled),
            )
            .await;
            release.send(()).unwrap();
            worker.await.unwrap();
            vfs.release(tool, opened.fh);
            sessions.shutdown().await.unwrap();
            let output = result
                .expect("timeout result waited for the blocking pool")
                .unwrap();
            assert_eq!(output.status, ToolStatus::Error);
            let error: Value = serde_json::from_slice(&output.bytes).unwrap();
            assert!(
                error["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("request timeout")
            );
        });
    }

    #[tokio::test]
    async fn named_servers_use_separate_deadlines_for_tools_and_resources() {
        use crate::{FsError, MountOptions, Vfs, parse_mount};
        use std::ffi::OsStr;

        let mut args = Vec::new();
        args.extend(["--request-timeout", "0.125", "unused-mount"].map(OsString::from));
        for name in ["short", "long"] {
            args.extend(["--server", name, "stdio://"].map(OsString::from));
            if name == "long" {
                args.extend(["--request-timeout", "3"].map(OsString::from));
            }
            args.push("--command".into());
            args.extend(server_command("--slow-requests"));
        }
        let (_, servers, default, _) = parse_mount(&args).unwrap();
        let mut options = MountOptions::posix("oxmcp-tool");
        options.request_timeout = default;
        let (vfs, sessions) = Vfs::connect(servers, options, None).await.unwrap();
        let view = vfs.view();
        let lookup = |components: &[&str]| {
            components.iter().fold(ROOT, |parent, name| {
                vfs.lookup(&view, parent, OsStr::new(name)).unwrap().ino
            })
        };
        let short_tool = lookup(&["short", "tools", "do_stuff"]);
        let long_tool = lookup(&["long", "tools", "do_stuff"]);
        let short_handle = vfs.open(&view, short_tool).await.unwrap().fh;
        let long_handle = vfs.open(&view, long_tool).await.unwrap().fh;
        let (short_call, long_call) = tokio::join!(
            vfs.invoke(&view, short_tool, short_handle, Map::new()),
            vfs.invoke(&view, long_tool, long_handle, Map::new()),
        );
        let short_call = short_call.unwrap();
        assert_eq!(short_call.status, ToolStatus::Error);
        let error: Value = serde_json::from_slice(&short_call.bytes).unwrap();
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains("request timeout")
        );
        assert_eq!(long_call.unwrap().status, ToolStatus::Json);
        assert!(vfs.release(short_tool, short_handle));
        assert!(vfs.release(long_tool, long_handle));

        let short_resource = lookup(&["short", "resources", "cache", "fixture", "default"]);
        let long_resource = lookup(&["long", "resources", "cache", "fixture", "default"]);
        let (short_read, long_read) = tokio::join!(
            vfs.open(&view, short_resource),
            vfs.open(&view, long_resource)
        );
        assert_eq!(short_read.err(), Some(FsError::Io));
        let long_read = long_read.unwrap();
        assert_eq!(
            vfs.read(&view, long_resource, long_read.fh, 0, 1)
                .unwrap()
                .as_ref(),
            b"1"
        );
        assert!(vfs.release(long_resource, long_read.fh));
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_tool_invocation_invalidates_cached_resource() {
        let (_server, mut lines, endpoint) = http_fixture(&["--stall-post"]).await;
        let args = [OsString::from(endpoint), OsString::from("unused-mount")];
        let (_, servers, _, _) = crate::parse_mount(&args).unwrap();
        let (vfs, sessions) =
            crate::Vfs::connect(servers, crate::MountOptions::posix("oxmcp-tool"), None)
                .await
                .unwrap();
        let view = vfs.view();
        let lookup = |components: &[&str]| {
            components.iter().fold(ROOT, |parent, name| {
                vfs.lookup(&view, parent, std::ffi::OsStr::new(name))
                    .unwrap()
                    .ino
            })
        };
        let resource = lookup(&["resources", "cache", "fixture", "default"]);
        let open = vfs.open(&view, resource).await.unwrap();
        assert_eq!(
            vfs.read(&view, resource, open.fh, 0, 1).unwrap().as_ref(),
            b"1"
        );
        assert!(vfs.release(resource, open.fh));

        let tool = lookup(&["tools", "do_stuff"]);
        let handle = vfs.open(&view, tool).await.unwrap().fh;
        let call = {
            let vfs = vfs.clone();
            let view = view.clone();
            tokio::spawn(async move { vfs.invoke(&view, tool, handle, Map::new()).await })
        };
        let marker = timeout(Duration::from_secs(3), lines.next_line()).await;
        assert_eq!(marker.unwrap().unwrap().as_deref(), Some("stalled"));
        call.abort();
        assert!(matches!(call.await, Err(error) if error.is_cancelled()));
        assert!(vfs.release(tool, handle));

        let open = vfs.open(&view, resource).await.unwrap();
        assert_eq!(
            vfs.read(&view, resource, open.fh, 0, 1).unwrap().as_ref(),
            b"2"
        );
        assert!(vfs.release(resource, open.fh));
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn tool_deadline_survives_a_blocked_stdio_write() {
        let mut command = server_command("--modern");
        command.push("--stop-reading".into());
        let service = connect("stdio://", &command, None, &[], None, Default::default())
            .await
            .unwrap()
            .session;
        service
            .peer()
            .send_request(ClientRequest::ListToolsRequest(ListToolsRequest::default()))
            .await
            .unwrap();
        let deadline = Duration::from_millis(250);
        let budget = Arc::new(tokio::sync::Semaphore::new(2));
        for (index, cancellable) in [false, true].into_iter().enumerate() {
            let (sender, live) = oneshot::channel();
            let cancelled = cancellable.then_some(live);
            let args = Map::from_iter([("data".into(), Value::String("x".repeat(1024 * 1024)))]);
            let result = timeout(
                Duration::from_secs(1),
                call_tool(
                    service.peer(),
                    "do_stuff",
                    args,
                    deadline,
                    cancelled,
                    Some(budget.clone().try_acquire_owned().unwrap()),
                ),
            )
            .await
            .expect("tool call must return even if the stdio peer stopped reading");
            // The first write is already blocked in the pipe. Only the guarded
            // stdio writer can discard the second request before it starts.
            let outcome = if index == 1 && cfg!(any(windows, target_os = "macos")) {
                NOT_SENT
            } else {
                UNKNOWN
            };
            assert_call_error(
                write_tool_output(result, Vec::new()).await.unwrap(),
                ServiceError::Timeout { timeout: deadline },
                outcome,
            );
            drop(sender);
        }
        tokio::time::sleep(CANCEL_TIMEOUT).await;
        #[cfg(any(windows, target_os = "macos"))]
        assert_eq!(budget.available_permits(), 1);
        assert!(!service.is_closed());
        timeout(Duration::from_secs(6), service.cancel())
            .await
            .unwrap()
            .unwrap();
        #[cfg(any(windows, target_os = "macos"))]
        assert_eq!(budget.available_permits(), 2);
    }

    #[test]
    fn omits_runtime_mime_larger_than_an_xattr() {
        let resource = Resource {
            uri: "test://fixture/resource".into(),
            digest: None,
            expected_size: None,
        };
        let result = serde_json::from_value(json!({
            "contents": [{
                "uri": resource.uri,
                "text": "resource bytes",
                "mimeType": "x".repeat(MAX_MIME_XATTR_BYTES + 1),
            }],
        }))
        .unwrap();
        let data = resource_data(result, &resource, FetchTime::now()).unwrap();
        assert_eq!(data.bytes.as_ref(), b"resource bytes");
        assert!(data.mime.is_none());
    }

    #[test]
    fn rejects_legacy_sse_schemes() {
        for scheme in ["sse+http", "sse+https"] {
            let uri = format!("{scheme}://127.0.0.1:0/sse");
            let args = ["/mount", "--server", "legacy", uri.as_str()].map(OsString::from);
            let error = crate::parse_mount(&args).err().unwrap();
            assert_eq!(
                error.to_string(),
                "expected an http(s) endpoint or stdio://"
            );
        }
    }

    #[test]
    fn only_populated_directories_appear_in_the_catalog() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            for (mode, extra, expected) in [
                ("--tools-only", vec![], vec!["tools"]),
                ("--resources-only", vec![], vec!["resources"]),
                ("--empty-lists", vec![], vec![]),
                (
                    "--empty-lists",
                    vec!["skill://one/SKILL.md".into()],
                    vec!["resources", "skills"],
                ),
                (
                    "--tools-only",
                    vec!["records://one".into()],
                    vec!["resources", "tools"],
                ),
            ] {
                let service = connect(
                    "stdio://",
                    &server_command(mode),
                    None,
                    &[],
                    None,
                    Default::default(),
                )
                .await
                .unwrap()
                .session;
                let tree = catalog(
                    "fixture",
                    &Source::live(service.peer().clone()).unwrap(),
                    &extra,
                    &ToolFilter::default(),
                    &crate::ToolForm::bash("oxmcp-tool"),
                    Paths::default(),
                )
                .await
                .unwrap();
                let root = tree.node(ROOT).unwrap();
                assert_eq!(
                    root.children
                        .iter()
                        .map(|(name, _)| name.as_str())
                        .collect::<Vec<_>>(),
                    expected
                );
                assert_eq!(root.nlink as usize, 2 + expected.len());
                service.cancel().await.unwrap();
            }
        });
    }

    #[test]
    fn dynamic_skill_directory_preserves_nested_manifest() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let service = connect("stdio://", &server_command("--modern"), None, &[], None, Default::default())
                .await
                .unwrap()
                .session;
            let client = service.peer();
            let source = Source::live(client.clone()).unwrap();
            let shared = "skill://live/refs/today";
            let nested_uri = "skill://live/refs/SKILL.md";
            let digest = format!("sha256:{:064}", 0);
            let nested = json!({
                "uri": nested_uri,
                "frontmatter": {"name": "refs", "description": "Nested skill"},
                "resources": [
                    {"uri": nested_uri, "digest": digest, "size": 0},
                    {"uri": shared, "digest": digest, "size": shared.len() + 1, "description": "Shared reference"},
                ],
            });
            let parent = json!({
                "uri": "skill://live/SKILL.md",
                "frontmatter": {"name": "live", "description": "Dynamic enclosing skill"},
                "resources": "dynamic",
            });
            for skills in [[nested.clone(), parent.clone()], [parent, nested]] {
                let mut paths = Paths::default();
                add_skills(&source, &mut paths, &skills, true).await.unwrap();
                let entry = catalog_resource(&paths, shared).unwrap();
                assert_eq!(entry.attrs[MIME], b"text/plain");
                assert_eq!(entry.attrs[DESCRIPTION], b"Shared reference");
                let Kind::Resource(resource) = &entry.kind else {
                    panic!("expected a skill file");
                };
                assert!(
                    read(client, resource, crate::DEFAULT_REQUEST_TIMEOUT)
                        .await
                        .unwrap_err()
                        .to_string()
                        .contains("digest mismatch")
                );
            }
            service.cancel().await.unwrap();
        });
    }

    #[tokio::test]
    async fn equivalent_manifest_rows_project_each_file_once() {
        let service = connect(
            "stdio://",
            &server_command("--modern"),
            None,
            &[],
            None,
            Default::default(),
        )
        .await
        .unwrap()
        .session;
        let uri = "repo://manual/SKILL.md";
        let support = "repo://manual/guide.txt";
        let digest = format!("sha256:{:064}", 0);
        let entry = json!({"uri": uri, "digest": digest, "size": 4});
        let guide = json!({"uri": support, "digest": digest, "size": 7, "name": "Guide"});
        let mut charges = Vec::new();
        for files in [vec![&entry, &guide], vec![&entry, &guide, &guide, &entry]] {
            let skill = json!({"uri": uri, "frontmatter": {"name": "Manual"}, "resources": files});
            let mut paths = Paths::default();
            let initial = paths.bytes.remaining();
            add_skills(
                &Source::live(service.peer().clone()).unwrap(),
                &mut paths,
                &[skill],
                false,
            )
            .await
            .unwrap();
            charges.push(initial - paths.bytes.remaining());
            assert_eq!(
                catalog_resource(&paths, uri).unwrap().attrs[FRONTMATTER],
                br#"{"name":"Manual"}"#
            );
            assert_eq!(
                catalog_resource(&paths, support).unwrap().attrs[crate::tree::NAME],
                b"Guide"
            );
        }
        assert_eq!(charges[0], charges[1]);
        service.cancel().await.unwrap();
    }

    #[test]
    fn posix_skill_manifest_uses_upstream_budget() {
        let entry = "skill://manual/SKILL.md";
        let digest = format!("sha256:{:064}", 0);
        let skills = [
            json!({"uri": entry, "resources": [
                {"uri": entry, "digest": digest, "size": 3},
                {"uri": "skill://manual/guide.txt", "digest": digest, "size": 7},
            ]}),
            json!({"uri": "skill://dynamic/SKILL.md", "resources": "dynamic"}),
        ];
        type UpstreamFile<'a> = (&'a Value, Option<(&'a str, u64)>, Option<&'a Value>, bool);
        let upstream_charge = 3 * 2 * size_of::<(&str, UpstreamFile)>() + 2 * size_of::<&str>();
        let budget = CatalogBudget::with_limit(upstream_charge);
        SkillManifests::collect(&skills, &budget, NamingPolicy::Posix).unwrap();
        assert_eq!(budget.remaining(), 0);
    }

    #[test]
    fn overlapping_manifests_validate_each_owner_and_retain_only_its_frontmatter() {
        let naming = NamingPolicy::Posix;
        let owner = "skill://team/SKILL.md";
        let nested = "skill://team/ops/SKILL.md";
        let digest = format!("sha256:{:064}", 0);
        let own_file = json!({"uri": owner, "digest": digest, "size": 3});
        let nested_file = json!({"uri": nested, "digest": digest, "size": 7});
        let parent = json!({"uri": owner, "resources": [&own_file, &nested_file]});
        let skill = json!({"uri": nested, "frontmatter": "first", "resources": [&nested_file]});
        let updated = json!({"uri": nested, "frontmatter": "latest", "resources": "dynamic"});
        let skills = [skill.clone(), updated, parent.clone()];
        let manifests =
            SkillManifests::collect(&skills, &CatalogBudget::default(), naming).unwrap();
        assert_eq!(manifests.files.len(), 2);
        assert_eq!(manifests.files[nested].frontmatter, Some(&json!("latest")));
        assert_eq!(
            manifests.files[nested].integrity,
            Some((digest.as_str(), 7))
        );

        for (field, different) in [
            ("size", json!(8)),
            ("digest", json!(format!("sha256:{:064}", 1))),
        ] {
            let mut conflicting = nested_file.clone();
            conflicting[field] = different;
            let single = json!({"uri": nested, "resources": [&nested_file, &conflicting]});
            let other = json!({"uri": nested, "resources": [&conflicting]});
            for skills in [vec![single], vec![parent.clone(), other]] {
                let error = SkillManifests::collect(&skills, &CatalogBudget::default(), naming)
                    .err()
                    .unwrap();
                assert!(error.to_string().contains("conflicting skill manifests"));
            }
        }
        // A different manifest listing this entry cannot satisfy its owner's requirement.
        let missing = json!({"uri": nested, "resources": []});
        let error = SkillManifests::collect(&[parent, missing], &CatalogBudget::default(), naming)
            .err()
            .unwrap();
        assert!(error.to_string().contains("skill manifest omits"));
    }

    #[test]
    fn stdio_discovery_and_integrity() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            for mode in ["--modern", "--legacy", "--corrupt"] {
                let cmd = server_command(mode);
                let service = connect("stdio://", &cmd, None, &[], None, Default::default())
                    .await
                    .unwrap()
                    .session;
                let tree = catalog(
                    "fixture",
                    &Source::live(service.peer().clone()).unwrap(),
                    &[],
                    &ToolFilter::default(),
                    &crate::ToolForm::bash("oxmcp-tool"),
                    Paths::default(),
                )
                .await
                .unwrap();
                let mut node = tree.node(ROOT).unwrap();
                for part in ["skills", "org", "demo", "SKILL.md"] {
                    node = tree.node(node.child(part).unwrap()).unwrap();
                }
                let Kind::Resource(resource) = &node.entry.kind else {
                    panic!("expected a skill file")
                };
                let data = read(service.peer(), resource, crate::DEFAULT_REQUEST_TIMEOUT).await;
                if mode == "--corrupt" {
                    assert!(data.err().unwrap().to_string().contains("digest mismatch"));
                } else {
                    assert!(data.unwrap().bytes.starts_with(b"---"));
                }
                service.cancel().await.unwrap();
            }
        });
    }
}
