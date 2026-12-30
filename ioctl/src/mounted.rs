// Modified in OxMCP.
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::Path;

use anyhow::{Context, Result, ensure};

#[cfg(target_os = "linux")]
use crate::linux::MountedTool;
#[cfg(target_os = "macos")]
use crate::macos::MountedTool;
use crate::mcp::{Group, Listing};

#[cfg(target_os = "macos")]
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

#[cfg(target_os = "macos")]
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

#[cfg(target_os = "macos")]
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
