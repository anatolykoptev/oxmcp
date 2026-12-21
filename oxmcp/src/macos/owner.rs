// Modified in OxMCP.
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const READY: u8 = b'R';
const ACK: u8 = b'K';

pub(super) fn start(args: &[OsString]) -> Result<()> {
    let (mut channel, child_end) = UnixStream::pair()?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("__owner")
        .args(args)
        .stdin(Stdio::from(OwnedFd::from(child_end)))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe and the closure touches no other state.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().context("starting the owner process")?;
    drop(command);
    let mut byte = [0];
    if channel.read_exact(&mut byte).is_err() || byte[0] != READY {
        let mut message = Vec::new();
        channel.take(16 * 1024).read_to_end(&mut message)?;
        let status = child.wait()?;
        bail!(
            "owner startup failed ({status}) {}",
            String::from_utf8_lossy(&message)
        );
    }

    // Rust's standard output wrapper can treat a bad descriptor as a sink.
    // Confirm an actual write before committing ownership to the caller.
    let mut output = std::fs::File::from(io::stdout().as_fd().try_clone_to_owned()?);
    output.write_all(format!("{}\n", child.id()).as_bytes())?;
    channel
        .write_all(&[ACK])
        .context("confirming the owner PID")
}

// The private socket occupies stdin only in the detached process. It carries
// startup diagnostics and the PID handshake, never requests or credentials.
fn channel() -> io::Result<UnixStream> {
    Ok(UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?))
}

pub(super) fn failed(error: &anyhow::Error) {
    if let Ok(mut stream) = channel() {
        let _ = write!(stream, "E{error:#}");
    }
}

pub(super) async fn ready() -> Result<()> {
    let socket = channel()?;
    socket.set_nonblocking(true)?;
    let mut stream = tokio::net::UnixStream::from_std(socket)?;
    stream.write_u8(READY).await?;
    // A launcher that lost its output cannot publish the PID. Return through
    // the normal mount cleanup path instead of leaving a hidden owner behind.
    let ack = tokio::time::timeout(Duration::from_secs(5), stream.read_u8()).await??;
    ensure!(ack == ACK, "owner PID was not acknowledged");
    Ok(())
}
