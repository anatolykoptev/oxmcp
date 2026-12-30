// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use nix::sys::statfs::{FUSE_SUPER_MAGIC, fstatfs};
use oxmcp_vfs::{FsError, Vfs, View};

use crate::protocol::*;

fn protocol_errno(error: ProtocolError) -> i32 {
    match error {
        ProtocolError::InvalidFrame => libc::EINVAL,
        ProtocolError::BudgetExceeded => libc::ENOSPC,
        ProtocolError::InputTooLarge => libc::E2BIG,
        ProtocolError::AlreadyRun => libc::EALREADY,
        ProtocolError::NotReady => libc::EAGAIN,
    }
}

pub const APPEND: u32 = nix::request_code_write!(b'M', 0x70, FRAME) as u32;
pub const RUN: u32 = nix::request_code_none!(b'M', 0x71) as u32;
pub const NEXT: u32 = nix::request_code_read!(b'M', 0x72, FRAME) as u32;
/// RUN for a caller that understands RUN_CONTENT. A daemon without it answers ENOTTY.
pub const RUN_EXT: u32 = nix::request_code_none!(b'M', 0x73) as u32;

/// Only a well-formed execution request needs a worker slot.
pub fn is_run(cmd: u32, input: usize, output: u32) -> bool {
    matches!(cmd, RUN | RUN_EXT) && input == 0 && output == 0
}
pub fn errno(error: FsError) -> i32 {
    match error {
        FsError::NotFound => libc::ENOENT,
        FsError::NotDirectory => libc::ENOTDIR,
        FsError::IsDirectory => libc::EISDIR,
        FsError::BadHandle => libc::EBADF,
        FsError::TooManyOpenFiles => libc::EMFILE,
        FsError::SnapshotBudget => libc::ENOSPC,
        FsError::NoAttribute => libc::ENODATA,
        FsError::NotTool => libc::ENOTTY,
        FsError::Io => libc::EIO,
    }
}

pub fn listxattr(vfs: &Vfs, view: &View, ino: u64) -> Result<Vec<u8>, i32> {
    let names = vfs.listxattr(view, ino).map_err(errno)?;
    Ok(names
        .into_iter()
        .flat_map(|name| name.bytes().chain([0]))
        .collect())
}

/// Linux's restricted ioctl framing is shared by the local and guest adapters.
#[derive(Default)]
pub struct Ioctls {
    calls: Mutex<HashMap<u64, Arc<Mutex<Call>>>>,
    budget: ByteBudget,
}

pub enum Prepared {
    Reply(Vec<u8>),
    Run(Run),
}

pub struct Run {
    extended: bool,
    ino: u64,
    fh: u64,
    input: BufferedInput,
    state: Arc<Mutex<Call>>,
    budget: ByteBudget,
}

impl Ioctls {
    pub fn with_byte_limit(limit: usize) -> Self {
        Self {
            calls: Mutex::default(),
            budget: ByteBudget::with_byte_limit(limit),
        }
    }

    pub fn clear(&self, vfs: &Vfs) {
        let mut calls = self.calls.lock().unwrap();
        vfs.clear_handles();
        calls.clear();
    }

    pub fn release(&self, vfs: &Vfs, ino: u64, fh: u64) {
        if vfs.release(ino, fh) {
            let call = self.calls.lock().unwrap().remove(&fh);
            drop(call);
        }
    }

    /// Prepare RUN synchronously so a later APPEND cannot race argument decoding.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare(
        &self,
        vfs: &Vfs,
        view: &View,
        ino: u64,
        fh: u64,
        cmd: u32,
        input: &[u8],
        output: u32,
    ) -> Result<Prepared, i32> {
        let state = {
            let mut calls = self.calls.lock().unwrap();
            vfs.validate_tool(view, ino, fh).map_err(errno)?;
            calls
                .entry(fh)
                .or_insert_with(|| Arc::new(Mutex::new(Call::Input(BufferedInput::default()))))
                .clone()
        };
        let mut call = state.lock().unwrap();
        match cmd {
            APPEND if input.len() == FRAME && output == 0 => {
                call.append(input, &self.budget).map_err(protocol_errno)?;
                Ok(Prepared::Reply(Vec::new()))
            }
            _ if is_run(cmd, input.len(), output) => {
                let input = call.begin().map_err(protocol_errno)?;
                drop(call);
                Ok(Prepared::Run(Run {
                    extended: cmd == RUN_EXT,
                    ino,
                    fh,
                    input,
                    state,
                    budget: self.budget.clone(),
                }))
            }
            NEXT if input.is_empty() && output as usize == FRAME => {
                Ok(Prepared::Reply(call.next().map_err(protocol_errno)?))
            }
            _ => Err(libc::ENOTTY),
        }
    }
}

impl Run {
    pub async fn execute(self, vfs: &Vfs, view: &View) -> Result<i32, i32> {
        let Self {
            extended,
            ino,
            fh,
            input,
            state,
            budget,
        } = self;
        let parsed = tokio::task::spawn_blocking(move || {
            serde_json::from_slice(input.as_slice()).map_err(|_| input)
        });
        let arguments = match parsed.await {
            Ok(Ok(arguments)) => arguments,
            Ok(Err(input)) => {
                *state.lock().unwrap() = Call::Input(input);
                return Err(libc::EINVAL);
            }
            Err(error) => {
                *state.lock().unwrap() = Call::Input(BufferedInput::default());
                eprintln!("oxmcp: decoding tool arguments: {error}");
                return Err(libc::EIO);
            }
        };
        let result = vfs.invoke(view, ino, fh, arguments).await.map_err(errno)?;
        state
            .lock()
            .unwrap()
            .finish(result.bytes, &budget)
            .map_err(protocol_errno)?;
        Ok(status_code(result.status, extended))
    }
}

fn ioctl(file: &File, cmd: u32, frame: Option<&mut [u8; FRAME]>) -> io::Result<i32> {
    let ptr = frame.map_or(std::ptr::null_mut(), |b| b.as_mut_ptr());
    // SAFETY: cmd describes either no argument or exactly FRAME initialized bytes. The buffer
    // lives through the syscall and the kernel copies it across the restricted FUSE ioctl ABI.
    let result = unsafe { libc::ioctl(file.as_raw_fd(), cmd as _, ptr) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}

pub(super) struct MountedTool {
    pub(super) tool: File,
}

impl MountedTool {
    pub(super) fn open(path: &Path) -> Result<Self> {
        let tool = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)
            .context("opening mounted tool")?;
        ensure!(
            tool.metadata()?.is_file() && fstatfs(&tool)?.filesystem_type() == FUSE_SUPER_MAGIC,
            "expected a mounted FUSE tool"
        );
        Ok(Self { tool })
    }

    pub(super) fn invoke(&mut self, input: &[u8]) -> Result<(Vec<u8>, i32)> {
        // FUSE accepts one call per open description. dup would share it, and opening
        // the original path again could pick up a different tool after discovery.
        let file = File::open(format!("/proc/self/fd/{}", self.tool.as_raw_fd()))
            .context("reopening mounted tool through /proc/self/fd")?;
        let (bytes, status) = exchange(&file, input, crate::lookup::BUFFER_LIMIT)?;
        ensure!(is_final_status(status), "invalid tool status");
        Ok((bytes, status))
    }
}

fn exchange(file: &File, input: &[u8], limit: usize) -> Result<(Vec<u8>, i32)> {
    for chunk in input.chunks(PAYLOAD) {
        ioctl(file, APPEND, Some(&mut frame(chunk))).context("appending ioctl arguments")?;
    }
    // A daemon without the extended statuses rejects RUN_EXT before it runs anything.
    let status = match ioctl(file, RUN_EXT, None) {
        Err(error) if error.raw_os_error() == Some(libc::ENOTTY) => ioctl(file, RUN, None),
        result => result,
    }
    .context("invoking mounted tool")?;
    let mut bytes = Vec::new();
    loop {
        let mut buf = [0; FRAME];
        ioctl(file, NEXT, Some(&mut buf)).context("reading ioctl result")?;
        let chunk =
            payload(&buf).map_err(|error| io::Error::from_raw_os_error(protocol_errno(error)))?;
        if chunk.is_empty() {
            break;
        }
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "tool result exceeds {limit} bytes"
        );
        bytes.extend_from_slice(chunk);
    }
    Ok((bytes, status))
}

pub fn invoke_cli(file: &Path, args: &[OsString]) -> Result<bool> {
    let (pretty, spill, args) = split_output_flags(args);
    let input = oxmcp_vfs::tool_input(args)?;
    let file = File::open(file).context("opening mounted tool")?;
    let (bytes, status) = exchange(&file, &input, usize::MAX)?;
    write_result(
        &bytes,
        pretty,
        spill,
        status,
        io::stdout().lock(),
        io::stderr().lock(),
    )
}
