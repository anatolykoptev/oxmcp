// Modified in OxMCP.
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use oxmcp_vfs::MAX_TOOL_INPUT;

use crate::lookup::{BUFFER_LIMIT, CHUNK_BYTES, Command, DIRECTORY, OpenName};
use crate::mcp::{Group, Listing};
use crate::protocol::split_output_flags;
use crate::write_result;

fn filesystem(file: &File) -> io::Result<libc::statfs> {
    let mut info = MaybeUninit::uninit();
    // SAFETY: fstatfs writes into the supplied storage on success.
    if unsafe { libc::fstatfs(file.as_raw_fd(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() })
}

fn open_at(dir: &File, name: &str, flags: i32) -> io::Result<File> {
    let name = CString::new(name)?;
    // SAFETY: the name is NUL-terminated and the flags do not create files.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | flags,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn lookup(dir: &File, command: Command) -> io::Result<()> {
    let name = CString::new(command.encode())?;
    let mut info = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the name is NUL-terminated and fstatat can write the stat buffer.
    if unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            info.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// Keep the descriptor open so a replacement path cannot retarget a session.
struct MountedTool {
    tool: File,
    inode: u64,
    calls: Option<File>,
}

impl MountedTool {
    fn open(path: &Path) -> Result<Self> {
        Self::bind(File::open(path).context("opening mounted tool")?)
    }

    fn bind(tool: File) -> Result<Self> {
        let calls = Some(channel(&tool)?);
        let inode = tool.metadata()?.ino();
        Ok(Self { tool, inode, calls })
    }

    fn invoke(&mut self, input: &[u8]) -> Result<(Vec<u8>, i32)> {
        ensure!(input.len() <= MAX_TOOL_INPUT, "tool arguments exceed 8 MiB");
        // Reopen the directory after a transport failure, never replay a call.
        let calls = match self.calls.take() {
            Some(calls) => calls,
            None => channel(&self.tool)?,
        };
        let result = invoke_open(self.inode, &calls, input);
        if result.is_ok() {
            self.calls = Some(calls);
        }
        result
    }
}

fn channel(tool: &File) -> Result<File> {
    let info = filesystem(tool).context("finding the tool's mount")?;
    // SAFETY: fstatfs supplies NUL-terminated filesystem and mount names.
    let kind = unsafe { CStr::from_ptr(info.f_fstypename.as_ptr()) };
    ensure!(kind.to_bytes() == b"nfs", "tool is outside an NFS mount");
    let mount = unsafe { CStr::from_ptr(info.f_mntonname.as_ptr()) };
    let root = File::open(Path::new(OsStr::from_bytes(mount.to_bytes())))?;
    let same_mount = filesystem(&root)?.f_fsid == info.f_fsid;
    ensure!(same_mount, "tool mount changed");
    open_at(&root, DIRECTORY, libc::O_DIRECTORY).context("opening the tool channel")
}

fn invoke_open(inode: u64, calls: &File, input: &[u8]) -> Result<(Vec<u8>, i32)> {
    let mut nonce = 0u128;
    // SAFETY: nonce is writable for exactly 16 bytes.
    unsafe { libc::arc4random_buf((&mut nonce as *mut u128).cast(), size_of::<u128>()) };
    let name = OpenName { tool: inode, nonce }.encode();
    let session = open_at(calls, &name, libc::O_DIRECTORY).context("opening a tool call")?;

    let result = exchange(&session, input);
    let _ = lookup(&session, Command::Close);
    result
}

fn exchange(session: &File, input: &[u8]) -> Result<(Vec<u8>, i32)> {
    let chunks = input.chunks(CHUNK_BYTES);
    let count = chunks.len() as u32;
    for (index, chunk) in chunks.enumerate() {
        lookup(session, Command::Input(index as u32, chunk.to_vec()))
            .context("appending tool arguments")?;
    }
    // A daemon without the extended statuses finds no `runx` name and runs nothing.
    match lookup(session, Command::RunExt(count)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            lookup(session, Command::Run(count))
        }
        result => result,
    }
    .context("starting the tool call")?;
    for index in 0.. {
        match lookup(session, Command::Wait(index)) {
            Ok(()) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("waiting for the tool"),
        }
    }
    let mut result =
        open_at(session, &Command::Result.encode(), 0).context("opening tool result")?;
    let mut status = [0; 4];
    result
        .read_exact(&mut status)
        .context("reading tool status")?;
    let status = i32::from_le_bytes(status);
    ensure!(
        crate::protocol::is_final_status(status),
        "invalid tool status"
    );
    let mut bytes = Vec::new();
    result
        .take(BUFFER_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .context("reading tool result")?;
    ensure!(bytes.len() <= BUFFER_LIMIT, "tool result exceeds 64 MiB");
    Ok((bytes, status))
}

pub fn invoke_cli(file: &Path, args: &[OsString]) -> Result<bool> {
    let (pretty, spill, args) = split_output_flags(args);
    invoke(|| MountedTool::open(file), args, pretty, spill)
}

/// Invoke the same open script that supplied the argument metadata.
pub fn invoke_from_file(file: File, args: &[OsString], pretty: bool, spill: bool) -> Result<bool> {
    invoke(|| MountedTool::bind(file), args, pretty, spill)
}

fn invoke(
    open: impl FnOnce() -> Result<MountedTool>,
    args: &[OsString],
    pretty: bool,
    spill: bool,
) -> Result<bool> {
    let input = oxmcp_vfs::tool_input(args)?;
    let (bytes, status) = open()?.invoke(&input)?;
    write_result(
        &bytes,
        pretty,
        spill,
        status,
        io::stdout().lock(),
        io::stderr().lock(),
    )
}

/// Serve JSON-line tool calls until EOF with the default output policy.
pub fn session_cli(file: &Path, input: impl io::BufRead, output: impl io::Write) -> Result<()> {
    session_cli_with_spill(file, true, input, output)
}

/// Keep large results inline when the client disables spilling.
pub fn session_cli_with_spill(
    file: &Path,
    spill: bool,
    input: impl io::BufRead,
    output: impl io::Write,
) -> Result<()> {
    let mut bound = None;
    crate::session::run(
        |arguments| {
            let tool = match &mut bound {
                Some(tool) => tool,
                None => bound.insert(MountedTool::open(file)?),
            };
            tool.invoke(arguments)
        },
        input,
        output,
        spill,
    )
}

/// Serve JSON lines on the same open script whose argument metadata was read.
pub fn session_from_file(
    file: File,
    input: impl io::BufRead,
    output: impl io::Write,
) -> Result<()> {
    let mut tool = MountedTool::bind(file)?;
    crate::session::run(|arguments| tool.invoke(arguments), input, output, true)
}

/// Serve the mounted tool `file` as the MCP tool `name` over JSON-RPC lines until EOF.
pub fn serve_cli(
    name: &str,
    file: &Path,
    input: impl io::BufRead,
    output: impl io::Write,
) -> Result<()> {
    let (listing, mut tool) = mounted_listing(file)?;
    crate::mcp::run(
        name,
        &listing,
        |arguments| tool.invoke(arguments),
        input,
        output,
    )
}

fn mounted_listing(file: &Path) -> Result<(Listing, MountedTool)> {
    // Bind discovery and all calls to one inode, even if a symlink changes.
    let tool = MountedTool::open(file)?;
    let mut script = Vec::new();
    (&tool.tool)
        .take(SCRIPT_LIMIT + 1)
        .read_to_end(&mut script)?;
    Ok((script_listing(&script), tool))
}

const SCRIPT_LIMIT: u64 = 1024 * 1024;

fn script_listing(script: &[u8]) -> Listing {
    let hints = (script.len() <= SCRIPT_LIMIT as usize)
        .then(|| oxmcp_vfs::parse_script(script).ok())
        .flatten();
    hints.map_or_else(Listing::default, |metadata| Listing {
        read_only: metadata.read_only,
        description: metadata.description,
        input_schema: metadata.input_schema,
        select: None,
    })
}

/// Check a tool name before advertising it to an MCP client.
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

/// List individual tools on a single connection and dispatch by their mounted names.
pub fn serve_route_cli(
    files: &[OsString],
    input: impl io::BufRead,
    output: impl io::Write,
) -> Result<()> {
    let files = group_files(files, 1)?;
    for key in files.keys() {
        validate_name(key)?;
    }
    let members = mounted_members(files)?;
    Group::routed(members)?.serve(None, MountedTool::invoke, input, output)
}

/// Expose a fixed set of independent read-only tools through one named MCP call.
pub fn serve_group_cli(
    name: &str,
    files: &[OsString],
    input: impl io::BufRead,
    output: impl io::Write,
) -> Result<()> {
    let members = mounted_members(group_files(files, 2)?)?;
    Group::new(name, members)?.serve(None, MountedTool::invoke, input, output)
}

type GroupFiles<'a> = std::collections::BTreeMap<String, (&'a Path, Option<String>)>;

fn mounted_members(
    files: GroupFiles<'_>,
) -> Result<std::collections::BTreeMap<String, (Listing, MountedTool)>> {
    ensure!(
        files.values().all(|(path, _)| path.is_absolute()),
        "TOOL_PATH must be absolute"
    );
    let mut members = std::collections::BTreeMap::new();
    for (key, (path, select)) in files {
        let (mut listing, tool) = mounted_listing(path)?;
        listing.select = select;
        members.insert(key, (listing, tool));
    }
    Ok(members)
}

fn group_files(mut files: &[OsString], minimum: usize) -> Result<GroupFiles<'_>> {
    let mut selections = std::collections::BTreeMap::new();
    while let [flag, args @ ..] = files
        && flag == "--select"
    {
        let [member, pointer, rest @ ..] = args else {
            anyhow::bail!("expected --select MEMBER POINTER");
        };
        let key = member.to_str().context("invalid --select member name")?;
        let pointer = pointer.to_str().context("expected a JSON pointer")?;
        ensure!(
            pointer.starts_with('/')
                && pointer
                    .split('~')
                    .skip(1)
                    .all(|s| s.starts_with(['0', '1'])),
            "--select requires a JSON pointer starting with /"
        );
        ensure!(
            selections.insert(key, pointer).is_none(),
            "duplicate --select member"
        );
        files = rest;
    }
    ensure!(
        (minimum..=8).contains(&files.len()),
        "expected {minimum} to 8 tools"
    );
    let mut members = std::collections::BTreeMap::new();
    for file in files {
        let path = Path::new(file);
        let key = path
            .file_name()
            .and_then(OsStr::to_str)
            .context("invalid tool name")?;
        ensure!(!members.contains_key(key), "duplicate tool name {key}");
        members.insert(
            key.to_owned(),
            (path, selections.remove(key).map(str::to_owned)),
        );
    }
    ensure!(selections.is_empty(), "unknown --select member");
    Ok(members)
}

/// Bind the same group to a pinned catalog, without a filesystem mount.
/// Without a group name each member is listed as its own tool.
pub async fn shared_group(
    name: Option<&str>,
    files: &[OsString],
    vfs: &oxmcp_vfs::Vfs,
    view: &oxmcp_vfs::View,
) -> Result<Group<u64>> {
    let mut members = std::collections::BTreeMap::new();
    for (key, (path, select)) in group_files(files, 2)? {
        let (server, tool) = path
            .to_str()
            .and_then(|s| s.split_once('/'))
            .context("expected SERVER/TOOL")?;
        ensure!(
            !matches!(server, "" | "." | "..") && tool == key,
            "expected SERVER/TOOL"
        );
        let mut ino = oxmcp_vfs::ROOT;
        for part in [server, "tools", tool] {
            ino = vfs
                .lookup(view, ino, OsStr::new(part))
                .map_err(|e| anyhow::anyhow!("looking up {}: {e:?}", path.display()))?
                .ino;
        }
        let fh = vfs
            .open(view, ino)
            .await
            .map_err(|e| anyhow::anyhow!("opening {key}: {e:?}"))?
            .fh;
        let bytes = vfs
            .validate_tool(view, ino, fh)
            .and_then(|()| vfs.read(view, ino, fh, 0, SCRIPT_LIMIT as u32 + 1));
        vfs.release(ino, fh);
        let bytes = bytes.map_err(|e| anyhow::anyhow!("reading {key}: {e:?}"))?;
        let mut listing = script_listing(bytes.as_ref());
        listing.select = select;
        members.insert(key, (listing, ino));
    }
    match name {
        Some(name) => Group::new(name, members),
        None => Group::routed(members),
    }
}
