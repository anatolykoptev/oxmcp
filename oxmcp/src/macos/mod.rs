// Modified in OxMCP.
mod calls;
mod ids;
mod local;
mod nfs;
mod owner;
mod shared;
mod system;

use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, OnceLock, mpsc};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use nfs3_server::stream::NfsStreamServer;
use oxmcp_vfs::{MountOptions, OpenLimits, Vfs, apply_default_cache_dir, parse_mount};
use tokio::net::UnixListener;
use tokio::sync::{Notify, oneshot, watch};
use tokio::task::JoinSet;

use self::nfs::{Adapter, NfsAdapter};
use self::system::{MountSource, Mountpoint, RuntimeDir, Signals};

const SYNOPSIS: &str = "\
oxmcp mount [--policy-command PROGRAM] [--policy-timeout SECONDS] [--request-timeout SECONDS] URI MOUNTPOINT [--resource URI]... [--bearer-token-file PATH | --bearer-token-command PROGRAM] [TOOL FILTERS]
oxmcp mount [--policy-command PROGRAM] [--policy-timeout SECONDS] stdio:// MOUNTPOINT [OPTIONS] [TOOL FILTERS] -- PROGRAM [ARGS...]
oxmcp mount [--policy-command PROGRAM] [--policy-timeout SECONDS] [--request-timeout SECONDS] MOUNTPOINT --server NAME URI [--resource URI]... [--bearer-token-env VAR | --bearer-token-file PATH | --bearer-token-command PROGRAM] [--request-timeout SECONDS] [TOOL FILTERS] [--server NAME URI ...]...
oxmcp mount [--policy-command PROGRAM] [--policy-timeout SECONDS] MOUNTPOINT --server NAME stdio:// [OPTIONS] [TOOL FILTERS] --command PROGRAM [ARGS...]
oxmcp owner [OPTIONS] MOUNTPOINT --server NAME URI --read-only-tools [OPTIONS]...
oxmcp unmount PID
oxmcp shared (NAME | --route) [--select MEMBER POINTER]... SERVER/TOOL SERVER/TOOL... -- [OPTIONS] SOCKET --server NAME URI [OPTIONS]...
oxmcp connect SOCKET
oxmcp local PORT TOKEN_COMMAND CACHE_DIR --idle-timeout SECONDS --server NAME --command PROGRAM [ARGS...] ...

local serves static tool catalogs on authenticated IPv4 loopback only. TOKEN_COMMAND prints
the same bearer credential that existing clients obtain from their credential helpers.

SOCKET is an absolute path in a private directory. Use one shared process per read-only trust boundary.
MOUNTPOINT is an empty directory owned by the current user or a new directory inside an existing directory.
owner starts one private background mount for named read-only servers and prints its PID when ready.
mount runs in the foreground. Press Ctrl+C, use unmount PID, or run umount MOUNTPOINT to stop it.";

fn usage() -> String {
    format!("{SYNOPSIS}\n{}", oxmcp_vfs::MOUNT_OPTIONS_HELP)
}

pub fn run() -> Result<()> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let help = |flag: &OsString| flag == "--help" || flag == "-h";
    if matches!(args.as_slice(), [flag] if help(flag))
        || matches!(args.as_slice(), [op, flag] if (op == "mount" || op == "owner" || op == "shared" || op == "local" || op == "connect") && help(flag))
    {
        writeln!(io::stdout().lock(), "{}", usage())?;
        return Ok(());
    }
    if matches!(args.as_slice(), [op, flag] if op == "unmount" && help(flag)) {
        writeln!(io::stdout().lock(), "oxmcp unmount PID")?;
        return Ok(());
    }

    if let [op, rest @ ..] = args.as_slice()
        && op == "owner"
    {
        return owner::start(rest);
    }
    oxmcp_vfs::set_diagnostic_sink(report);
    if let [op, socket] = args.as_slice()
        && op == "connect"
    {
        return shared::connect(socket.as_ref());
    }
    let background = args.first().is_some_and(|op| op == "__owner");
    let mut builder = if args
        .first()
        .is_some_and(|op| op == "shared" || op == "local")
    {
        tokio::runtime::Builder::new_current_thread()
    } else {
        tokio::runtime::Builder::new_multi_thread()
    };
    if background {
        // Serve NFS independently of the launcher without a thread for every CPU.
        builder.worker_threads(1);
    }
    let runtime = builder.enable_all().build()?;
    let result = runtime.block_on(async {
        match args.as_slice() {
            [op, pid] if op == "unmount" => {
                let pid = pid
                    .to_str()
                    .and_then(|pid| pid.parse().ok())
                    .context("invalid mount process ID")?;
                system::unmount_pid(pid).await
            }
            [op, rest @ ..] if op == "local" => local::run(rest).await,
            [op, rest @ ..] if op == "shared" => shared::run(rest).await,
            [op, rest @ ..] if op == "mount" || background => mount(rest, background).await,
            _ => bail!("{}", usage()),
        }
    });
    if background && let Err(error) = &result {
        owner::failed(error);
    }
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|requested| *requested).await;
}

/// Ask the installed helper whether it understands `script`, by an explicit flag rather than
/// by parsing help text. An old helper rejects the flag, a hung one is killed after a moment.
async fn helper_supports_script(helper: &std::path::Path) -> bool {
    use std::process::Stdio;
    use tokio::process::Command;

    if !helper.is_absolute() {
        return false;
    }
    let Ok(mut child) = Command::new(helper)
        .kill_on_drop(true)
        .env_clear()
        .arg(oxmcp_vfs::SCRIPT_PROBE)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
        Ok(Ok(status)) => status.success(),
        _ => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            false
        }
    }
}

fn mount_options(helper: std::path::PathBuf, request_timeout: Duration) -> MountOptions {
    let mut options = MountOptions::posix(helper);
    options.request_timeout = request_timeout;
    options.retry_failed = true;
    options
}

struct Shutdown {
    requested: watch::Receiver<bool>,
    serving: watch::Sender<bool>,
    first: Option<oneshot::Receiver<Result<Option<system::StopRequest>>>>,
    force: Arc<Notify>,
}

impl Shutdown {
    async fn handoff(&mut self) -> Result<()> {
        let Some(first) = self.first.take() else {
            return Ok(());
        };
        self.serving.send_replace(false);
        let requested = *self.requested.borrow();
        if requested && let Some(request) = first.await.context("stop listener")?? {
            request.wait_for_detach().await;
        }
        Ok(())
    }
}

async fn mount(args: &[OsString], background: bool) -> Result<()> {
    let (path, mut servers, request_timeout, share_users) = parse_mount(args)?;
    if background {
        ensure!(share_users.is_none(), "owner requires a private mount");
        for server in &servers {
            server.validate_owner()?;
        }
    }
    apply_default_cache_dir(&mut servers);
    let mut signals = Signals::install().context("installing signal handlers")?;
    let helper = std::env::current_exe()?
        .canonicalize()?
        .with_file_name("oxmcp-tool");
    let metadata = helper.metadata().with_context(|| {
        format!(
            "locating {} (install it with `cargo install oxmcp-tool` or keep it next to oxmcp)",
            helper.display()
        )
    })?;
    ensure!(
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        "{} is not executable",
        helper.display()
    );
    let point = Mountpoint::prepare(path, background)?;
    let runtime_dir = RuntimeDir::create()?;
    let control = runtime_dir
        .bind_control()
        .context("binding the control socket")?;
    let nfs = runtime_dir.bind_nfs().context("binding the NFS socket")?;
    let source = MountSource::new(
        &runtime_dir.nfs_path(),
        oxmcp_vfs::Server::any_progressive_start(&servers),
    )?;
    let native = helper_supports_script(&helper).await;
    let options = mount_options(helper, request_timeout);
    let limits = OpenLimits {
        handles: 8192,
        snapshot_bytes: 256 * 1024 * 1024,
    };

    let (request_stop, requested) = watch::channel(false);
    let (serving, mut active) = watch::channel(false);
    let (control_result, first) = oneshot::channel();
    let mut shutdown = Shutdown {
        requested,
        serving,
        first: Some(first),
        force: Arc::new(Notify::new()),
    };
    let force = shutdown.force.clone();
    let watcher = tokio::spawn(async move {
        let mut result = tokio::select! {
            _ = signals.wait() => Ok(None),
            result = system::receive_stop(&control) => result.map(Some).context("receiving a stop request"),
        };
        request_stop.send_replace(true);
        // K permits the caller to detach. Do not send it while MCP calls are possible.
        let _ = active.wait_for(|serving| !*serving).await;
        if let Ok(Some(request)) = &mut result {
            request.acknowledge().await;
        }
        let mut listening = result.is_ok();
        let _ = control_result.send(result);
        // A caller with access can finish a stop while the first caller or
        // the owner waits for a permission decision.
        loop {
            tokio::select! {
                biased;
                _ = signals.wait() => break,
                result = system::receive_stop(&control), if listening => match result {
                    Ok(mut request) => request.acknowledge().await,
                    Err(_) => listening = false,
                },
            }
        }
        force.notify_one();
    });
    let outcome = async {
        let Some((vfs, sessions)) = Vfs::connect_macos(
            servers,
            options,
            limits,
            stopped(&mut shutdown.requested),
            native,
        )
        .await?
        else {
            return Ok(());
        };
        let result = match Adapter::new(vfs, share_users) {
            Ok(fs) => {
                serve(
                    &point,
                    &source,
                    nfs,
                    Arc::new(fs),
                    &mut shutdown,
                    background,
                )
                .await
            }
            Err(error) => Err(anyhow::anyhow!("building the NFS catalog: {error:?}")),
        };
        result.and(sessions.shutdown().await)
    }
    .await;

    let outcome = outcome.and(shutdown.handoff().await);
    watcher.abort();
    let watcher_outcome = watcher.await;
    if let Err(error) = watcher_outcome
        && !error.is_cancelled()
    {
        return outcome.and(Err(error).context("stop listener"));
    }
    outcome
}

async fn serve(
    point: &Mountpoint,
    source: &MountSource,
    listener: UnixListener,
    fs: Arc<Adapter>,
    shutdown: &mut Shutdown,
    background: bool,
) -> Result<()> {
    // Publish this before mount checks the stop flag. A stop during server
    // discovery can be acknowledged without waiting for child processes.
    shutdown.serving.send_replace(true);
    let mut server = tokio::spawn(serve_nfs(listener, fs.clone()));
    let mut mounted = None;
    let mut confirmed_gone = false;
    let mut listener_exited = false;
    let result = async {
        if !point
            .mount(source, &mut shutdown.requested)
            .await
            .with_context(|| format!("mounting {}", point.path().display()))?
        {
            return Ok(());
        }
        let entry = mounted.insert(
            source
                .mounted()?
                .context("NFS mount did not appear in the mount table")?,
        );
        point.verify_mounted_at(entry.path())?;
        if background {
            ensure!(
                !*shutdown.requested.borrow(),
                "owner stopped during startup"
            );
            owner::ready().await?;
        } else {
            report(format_args!(
                "Mounted {} (PID {})",
                entry.path().display(),
                std::process::id()
            ));
        }
        let mut tick = tokio::time::interval(system::MOUNT_POLL);
        let active = async {
            let mut reported = false;
            loop {
                tick.tick().await;
                match entry.present() {
                    Ok(false) => {
                        confirmed_gone = true;
                        return Ok(());
                    }
                    Err(error) if !reported => {
                        report(format_args!("reading the mount table: {error}; will retry"));
                        reported = true;
                    }
                    Ok(true) | Err(_) => {}
                }
                fs.expire();
            }
        };
        tokio::select! {
            biased;
            _ = stopped(&mut shutdown.requested) => Ok(()),
            result = active => result,
            result = &mut server => {
                listener_exited = true;
                result.context("NFS listener task").and_then(|result| result.context("serving NFS"))
            }
        }
    }
    .await;
    fs.shutdown();
    let result = result.and(shutdown.handoff().await);
    // Recover the exact source even if the mount helper was interrupted
    // after the kernel mounted the filesystem.
    let cleanup = async {
        if confirmed_gone {
            return Ok(());
        }
        let mut last_error = None;
        loop {
            let attempt = async {
                if last_error.is_some() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                if mounted.is_none() {
                    mounted = source.mounted()?;
                }
                match &mut mounted {
                    Some(entry) => entry.unmount(Some(point)).await,
                    None => Ok(()),
                }
            };
            let error = tokio::select! {
                biased;
                // A second signal stops retries, but never the first attempt.
                _ = shutdown.force.notified(), if last_error.is_some() => {
                    return Err(last_error.unwrap());
                }
                result = attempt => match result {
                    Ok(()) => return Ok(()),
                    Err(error) => error,
                }
            };
            if last_error.is_none() {
                if listener_exited {
                    report(format_args!("{error:#}; oxmcp will retry unmounting"));
                } else {
                    report(format_args!(
                        "{error:#}; the NFS server keeps running and oxmcp will retry unmounting"
                    ));
                }
            }
            last_error = Some(error);
        }
    }
    .await;
    if !listener_exited {
        server.abort();
        let _ = server.await;
    }
    if let (Err(error), Err(unmount)) = (&result, &cleanup) {
        bail!("{error:#}\nunmount failed: {unmount:#}");
    }
    result.and(cleanup)
}

const CONNECTIONS: usize = 32;

async fn serve_nfs(listener: UnixListener, fs: Arc<Adapter>) -> io::Result<()> {
    let server = Arc::new(NfsStreamServer::read_only(NfsAdapter(fs)));
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            _ = clients.join_next(), if !clients.is_empty() => {}
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                if clients.len() < CONNECTIONS {
                    let server = server.clone();
                    clients.spawn(async move { let _ = server.serve(stream).await; });
                }
            }
        }
    }
}

pub fn report_at_exit(message: std::fmt::Arguments<'_>) {
    let message = message.to_string();
    let (written, done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = writeln!(io::stderr().lock(), "{message}");
        let _ = written.send(());
    });
    let _ = done.recv_timeout(Duration::from_millis(100));
}

fn report(message: std::fmt::Arguments<'_>) {
    static QUEUE: OnceLock<mpsc::SyncSender<String>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (sender, receiver) = mpsc::sync_channel::<String>(32);
        std::thread::spawn(move || {
            while let Ok(message) = receiver.recv() {
                let _ = writeln!(io::stderr().lock(), "{message}");
            }
        });
        sender
    });
    let _ = queue.try_send(message.to_string());
}

pub fn validate_name(name: &str) -> Result<()> {
    const MAX_NAME: usize = 128;
    ensure!(
        (1..=MAX_NAME).contains(&name.len())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')),
        "NAME must be 1 to {MAX_NAME} characters from A-Z, a-z, 0-9, _, - and ."
    );
    Ok(())
}
