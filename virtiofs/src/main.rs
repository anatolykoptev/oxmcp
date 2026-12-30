// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
#[cfg(target_os = "linux")]
mod fs;
#[cfg(target_os = "linux")]
mod transport;

use std::process::ExitCode;

#[cfg(target_os = "linux")]
use {
    anyhow::{Context, Result, ensure},
    oxmcp_vfs::{MountOptions, OpenLimits, Vfs, apply_default_cache_dir, parse_mount},
    signal_hook_registry::SigId,
    std::ffi::OsString,
    std::fs::{remove_file, symlink_metadata},
    std::io,
    std::os::fd::AsRawFd,
    std::os::unix::fs::{FileTypeExt, MetadataExt},
    std::os::unix::net::{UnixListener, UnixStream},
    std::path::{Path, PathBuf},
    std::thread,
    tokio::io::AsyncReadExt,
    tokio::runtime::Runtime,
    tokio::sync::oneshot,
    vhost::vhost_user::Listener,
};

#[cfg(target_os = "linux")]
const USAGE: &str = "Usage:
  oxmcp-virtiofs --guest-helper PATH [--uid UID] [--gid GID] [--policy-command PROGRAM] [--policy-timeout SECONDS] [--request-timeout SECONDS] URL SOCKET [options] [tool filters]
  oxmcp-virtiofs --guest-helper PATH [--uid UID] [--gid GID] [--policy-command PROGRAM] [--policy-timeout SECONDS] [--request-timeout SECONDS] SOCKET --server NAME URL [--request-timeout SECONDS] [options] [tool filters] ...

Use the existing oxmcp mount options with a Unix socket path in place of the
mountpoint. PATH is the absolute path to the oxmcp-tool helper inside the guest.
For each HTTP server, --bearer-token-command PROGRAM supplies a refreshable bearer token.
--policy-command reads each tool call as JSON on stdin. Exit status 0 allows it.
--policy-timeout SECONDS sets its time limit, up to 300 seconds (default 5).
Tool filters per server: [--allow-tool PATTERN]... [--deny-tool PATTERN]... [--read-only-tools]
Put filters before -- for single-server stdio or before --command for named stdio.
UID and GID default to the daemon's effective user and group IDs.";

#[cfg(target_os = "linux")]
const OPEN_LIMITS: OpenLimits = OpenLimits {
    handles: 1024,
    snapshot_bytes: 64 * 1024 * 1024,
};

#[cfg(target_os = "linux")]
struct Socket {
    path: PathBuf,
    device: u64,
    inode: u64,
}

#[cfg(target_os = "linux")]
impl Socket {
    fn bind(path: &Path) -> Result<(Self, Listener)> {
        // SAFETY: only the main thread exists during bind. The private mode is
        // applied atomically at creation and the original mask is immediately restored.
        let listener = unsafe {
            let previous = libc::umask(0o177);
            let listener = UnixListener::bind(path);
            libc::umask(previous);
            listener
        }
        .with_context(|| format!("binding vhost-user socket {}", path.display()))?;
        let metadata = symlink_metadata(path)?;
        ensure!(
            metadata.file_type().is_socket(),
            "vhost-user socket path changed"
        );
        Ok((
            Self {
                path: path.into(),
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            Listener::from(listener),
        ))
    }
}

#[cfg(target_os = "linux")]
impl Drop for Socket {
    fn drop(&mut self) {
        if let Ok(metadata) = symlink_metadata(&self.path)
            && metadata.file_type().is_socket()
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
        {
            let _ = remove_file(&self.path);
        }
    }
}

#[cfg(target_os = "linux")]
struct ShutdownSignals(Vec<SigId>);

#[cfg(target_os = "linux")]
impl ShutdownSignals {
    fn register() -> io::Result<(Self, UnixStream)> {
        let (receiver, sender) = UnixStream::pair()?;
        receiver.set_nonblocking(true)?;
        let mut handlers = Self(Vec::new());
        for signal in [libc::SIGINT, libc::SIGTERM] {
            let sender = sender.try_clone()?;
            let code = [128 + signal as u8];
            // SAFETY: the callback owns the socket and only calls async-signal-safe send.
            // Nonblocking sends cannot wait. A full socket already has a wakeup queued.
            handlers.0.push(unsafe {
                signal_hook_registry::register(signal, move || {
                    libc::send(
                        sender.as_raw_fd(),
                        code.as_ptr().cast(),
                        code.len(),
                        libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                    );
                })
            }?);
        }
        Ok((handlers, receiver))
    }
}

#[cfg(target_os = "linux")]
impl Drop for ShutdownSignals {
    fn drop(&mut self) {
        for id in self.0.drain(..) {
            signal_hook_registry::unregister(id);
        }
    }
}

#[cfg(target_os = "linux")]
fn run(args: &[OsString]) -> Result<ExitCode> {
    if matches!(args, [arg] if arg == "--help" || arg == "-h") {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    let [flag, helper, rest @ ..] = args else {
        anyhow::bail!("{USAGE}");
    };
    ensure!(flag == "--guest-helper", "{USAGE}");
    let helper = Path::new(helper);
    ensure!(
        helper.is_absolute(),
        "--guest-helper requires an absolute guest path"
    );

    // SAFETY: these getters take no arguments and always succeed.
    let (mut uid, mut gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let mut mount_args = rest;
    while let [flag, args @ ..] = mount_args {
        let id = match flag.to_str() {
            Some("--uid") => &mut uid,
            Some("--gid") => &mut gid,
            _ => break,
        };
        let invalid_id = || format!("{} requires a numeric ID", flag.to_string_lossy());
        let (value, rest) = args.split_first().with_context(invalid_id)?;
        *id = value
            .to_str()
            .and_then(|value| value.parse().ok())
            .with_context(invalid_id)?;
        mount_args = rest;
    }
    let (socket, mut servers, request_timeout, share_users) = parse_mount(mount_args)?;
    ensure!(
        !oxmcp_vfs::Server::any_lazy_start(&servers),
        "--lazy-start requires a FUSE or macOS NFS mount"
    );
    anyhow::ensure!(
        share_users.is_none(),
        "mount sharing is supported only on macOS"
    );
    apply_default_cache_dir(&mut servers);
    let mut options = MountOptions::posix(helper);
    options.request_timeout = request_timeout;
    options.retry_failed = true;
    let (_signals, shutdown) = ShutdownSignals::register()?;
    let (socket, mut listener) = Socket::bind(socket)?;

    let runtime = Runtime::new()?;
    runtime.block_on(async {
        let mut shutdown = tokio::net::UnixStream::from_std(shutdown)?;
        let shutdown = async {
            Ok(ExitCode::from(
                shutdown
                    .read_u8()
                    .await
                    .context("reading shutdown signal")?,
            ))
        };
        tokio::pin!(shutdown);
        let (vfs, sessions) = tokio::select! {
            biased;
            signal = &mut shutdown => return signal,
            result = Vfs::connect(servers, options, Some(OPEN_LIMITS)) => result?,
        };
        let fs = fs::GuestFs::new(vfs, runtime.handle().clone(), uid, gid);
        let serve = async move {
            let (send, receive) = oneshot::channel();
            // The vhost API blocks in accept/wait. On a signal, the process exit
            // closes the listener and connection after the main task cleans up.
            thread::Builder::new()
                .name("oxmcp-vhost".into())
                .spawn(move || {
                    let result = transport::serve(fs, &mut listener);
                    drop(listener);
                    let _ = send.send(result);
                })?;
            receive.await.context("vhost-user thread exited")?
        };
        let result = tokio::select! {
            biased;
            signal = &mut shutdown => signal,
            result = serve => result.map(|()| ExitCode::SUCCESS),
        };
        // Release the name even while closing the MCP sessions or a guest is still connected.
        drop(socket);
        let stopped = sessions.shutdown().await;
        result.and_then(|status| stopped.map(|()| status))
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn guest_directory_reads_refresh_a_silent_server() -> Result<()> {
        use fuse_backend_rs::api::filesystem::{Context as GuestContext, FileSystem};
        use std::time::Duration;

        let dir = tempfile::tempdir()?;
        let change = dir.path().join("change");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let args = [
            "stdio://".into(),
            "/mount".into(),
            "--".into(),
            "python3".into(),
            fixture.into(),
            "--tools-only".into(),
            "--tool-change".into(),
            change.clone().into(),
        ];
        let (_, servers, _, _) = parse_mount(&args)?;
        let (vfs, sessions) =
            Vfs::connect(servers, MountOptions::posix("/oxmcp-tool"), None).await?;
        let guest = fs::GuestFs::new(vfs.clone(), tokio::runtime::Handle::current(), 0, 0);
        let ctx = GuestContext::default();
        let tools = guest.lookup(&ctx, oxmcp_vfs::ROOT, c"tools")?.inode;
        guest.lookup(&ctx, tools, c"do_stuff")?;

        for listing in [true, false] {
            let before = vfs.view().number();
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(30)).await;
            tokio::time::resume();
            let (added, removed) = if listing {
                std::fs::write(&change, b"")?;
                guest.readdir(&ctx, tools, 0, 4096, 0, &mut |_| Ok(1))?;
                (c"new_tool", c"do_stuff")
            } else {
                std::fs::remove_file(&change)?;
                guest.lookup(&ctx, oxmcp_vfs::ROOT, c"tools")?;
                (c"do_stuff", c"new_tool")
            };
            let update = tokio::time::timeout(Duration::from_secs(3), async {
                while vfs.view().number() == before {
                    tokio::task::yield_now().await;
                }
            })
            .await;
            assert!(update.is_ok(), "guest did not publish {added:?}");
            guest.lookup(&ctx, tools, added)?;
            assert_eq!(
                guest
                    .lookup(&ctx, tools, removed)
                    .err()
                    .and_then(|e| e.raw_os_error()),
                Some(libc::ENOENT)
            );
        }
        sessions.shutdown().await
    }

    #[test]
    fn missing_guest_id_value_identifies_the_option() {
        for flag in ["--uid", "--gid"] {
            let args = ["--guest-helper", "/usr/bin/oxmcp-tool", flag].map(OsString::from);
            assert_eq!(
                run(&args).unwrap_err().to_string(),
                format!("{flag} requires a numeric ID")
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    // SAFETY: first statement of main: no thread or runtime exists yet.
    unsafe {
        oxmcp_vfs::take_token_env();
    }
    // Debug builds only: lets the startup test prove which variables a child would inherit.
    #[cfg(debug_assertions)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "__print-env-names")
    {
        for (name, _) in std::env::vars_os() {
            println!("{}", name.to_string_lossy());
        }
        return ExitCode::SUCCESS;
    }
    match run(&std::env::args_os().skip(1).collect::<Vec<_>>()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("oxmcp-virtiofs: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("oxmcp-virtiofs: Linux only");
    ExitCode::FAILURE
}
