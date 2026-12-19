// Modified in OxMCP.
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use oxmcp_ioctl::lookup::{Arguments, BUFFER_LIMIT};
use oxmcp_ioctl::{ByteBudget, Group, shared_group};
use oxmcp_vfs::{Caller, MountOptions, Vfs, View, apply_default_cache_dir, parse_mount};
use tokio::net::UnixListener;
use tokio::runtime::Handle;
use tokio::sync::{Semaphore, oneshot, watch};
use tokio::task::JoinSet;

use super::system::{Signals, uid};
use super::{CONNECTIONS, calls, report, validate_name};

const HELLO: &[u8] = b"OxMCP/1\n";

fn private_parent(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "SOCKET must be absolute");
    let dir = path
        .parent()
        .context("missing socket directory")?
        .symlink_metadata()?;
    ensure!(
        dir.is_dir() && dir.uid() == uid() && dir.mode() & 0o777 == 0o700,
        "SOCKET requires a private directory owned by you with mode 0700"
    );
    Ok(())
}

// Keep the per-client adapter free of the catalog and the async runtime.
pub(super) fn connect(path: &Path) -> Result<()> {
    private_parent(path)?;
    let info = path.symlink_metadata()?;
    ensure!(
        info.file_type().is_socket() && info.uid() == uid() && info.mode() & 0o777 == 0o600,
        "expected a private OxMCP socket"
    );
    let mut socket = UnixStream::connect(path)?;
    let (mut owner, mut group) = (0, 0);
    // SAFETY: the socket stays open and both output pointers are valid.
    if unsafe { libc::getpeereid(socket.as_raw_fd(), &mut owner, &mut group) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    ensure!(owner == uid(), "unexpected server owner");
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut hello = [0; HELLO.len()];
    socket.read_exact(&mut hello)?;
    ensure!(hello == HELLO, "unexpected shared protocol");
    socket.set_read_timeout(None)?;
    let mut writer = socket.try_clone()?;
    std::thread::Builder::new().spawn(move || {
        if let Err(error) = io::copy(&mut io::stdin().lock(), &mut writer) {
            report(format_args!("relaying client input: {error}"));
        }
        // The service may have already closed its end.
        let _ = writer.shutdown(Shutdown::Write);
    })?;
    io::copy(&mut socket, &mut io::stdout().lock())?;
    Ok(())
}

struct Bound<'a> {
    path: &'a Path,
    identity: fs::Metadata,
}

impl Drop for Bound<'_> {
    fn drop(&mut self) {
        if let Ok(now) = self.path.symlink_metadata()
            && (now.dev(), now.ino()) == (self.identity.dev(), self.identity.ino())
            && let Err(error) = fs::remove_file(self.path)
        {
            report(format_args!("removing shared socket: {error}"));
        }
    }
}

pub(super) async fn run(args: &[OsString]) -> Result<()> {
    let split = args
        .iter()
        .position(|a| a == "--")
        .context("missing -- before server options")?;
    let (group, options) = args.split_at(split);
    let (name, files) = group.split_first().context("missing group name")?;
    let name = name.to_str().context("invalid group name")?;
    validate_name(name)?;
    let (path, mut servers, timeout, sharing) = parse_mount(&options[1..])?;
    ensure!(
        sharing.is_none(),
        "shared only accepts clients with your UID"
    );
    private_parent(path)?;
    ensure!(!path.try_exists()?, "SOCKET already exists");
    let mut signals = Signals::install()?;
    apply_default_cache_dir(&mut servers);
    // The logical catalog supplies tool metadata only. No script is executed.
    let mut opts = MountOptions::posix("/oxmcp-tool");
    opts.request_timeout = timeout;
    opts.retry_failed = false;
    let Some((vfs, sessions)) =
        Vfs::connect_cancellable(servers, opts, None, signals.wait()).await?
    else {
        return Ok(());
    };
    let result = async {
        let view = vfs.view();
        let group = shared_group(files, &vfs, &view).await?;
        let service = Arc::new(Service {
            vfs,
            view,
            group,
            name: name.to_owned(),
            slots: Semaphore::new(calls::MAX_RUNNING),
            budget: ByteBudget::with_byte_limit(BUFFER_LIMIT),
        });
        let listener = UnixListener::bind(path)?;
        let _bound = Bound {
            path,
            identity: path.symlink_metadata()?,
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        report(format_args!(
            "Listening on {} (PID {})",
            path.display(),
            std::process::id()
        ));
        listen(listener, service, &mut signals).await
    }
    .await;
    result.and(sessions.shutdown().await)
}

struct Service {
    vfs: Arc<Vfs>,
    view: Arc<View>,
    group: Group<u64>,
    name: String,
    slots: Semaphore,
    budget: ByteBudget,
}

impl Service {
    fn session(&self, mut socket: UnixStream, stop: watch::Receiver<()>) -> Result<()> {
        let runtime = Handle::current();
        socket.write_all(HELLO)?;
        self.group.clone().serve(
            &self.name,
            Some(&self.budget),
            |ino, bytes| {
                let mut stop = stop.clone();
                runtime.block_on(async {
                    let _slot = tokio::select! {
                        biased;
                        _ = stop.changed() => anyhow::bail!("shared process stopped"),
                        permit = self.slots.acquire() => permit?,
                    };
                    let input = Arguments::from_json(bytes, &self.budget)
                        .map_err(|e| anyhow::anyhow!("rejected tool arguments: {e:?}"))?;
                    let uid = uid();
                    let origin = calls::Origin {
                        caller: Some(Caller {
                            uid,
                            user: oxmcp_vfs::user_name(uid),
                        }),
                        extended: true,
                    };
                    let (cancel, cancelled) = oneshot::channel();
                    let call = calls::invoke(
                        self.vfs.clone(),
                        self.view.clone(),
                        *ino,
                        input,
                        self.budget.clone(),
                        cancelled,
                        origin,
                    );
                    tokio::pin!(call);
                    let packet = tokio::select! {
                        packet = &mut call => packet,
                        _ = stop.changed() => {
                            drop(cancel);
                            call.await
                        }
                    };
                    Ok(packet.into_result())
                })
            },
            BufReader::new(&socket),
            &socket,
        )
    }
}

// A blocking reader cannot be aborted by dropping a Tokio task. Wake it on shutdown.
struct Peer(UnixStream);
impl Drop for Peer {
    fn drop(&mut self) {
        // A disconnected peer already woke its reader.
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

async fn listen(
    listener: UnixListener,
    service: Arc<Service>,
    signals: &mut Signals,
) -> Result<()> {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            _ = signals.wait() => break,
            _ = clients.join_next(), if !clients.is_empty() => {}
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                if clients.len() >= CONNECTIONS || !stream.peer_cred().is_ok_and(|cred| cred.uid() == uid()) {
                    continue;
                }
                let stream = stream.into_std()?;
                stream.set_nonblocking(false)?;
                let peer = Peer(stream.try_clone()?);
                let service = service.clone();
                clients.spawn(async move {
                    let (cancel, stop) = watch::channel(());
                    let result = tokio::task::spawn_blocking(move || service.session(stream, stop)).await;
                    drop((peer, cancel));
                    if !matches!(result, Ok(Ok(()))) {
                        report(format_args!("shared session ended with an error"));
                    }
                });
            }
        }
    }
    clients.shutdown().await;
    Ok(())
}
