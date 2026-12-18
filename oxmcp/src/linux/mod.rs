// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
mod fs;

use anyhow::{Context, Result, ensure};
use fuser::MountOption;
use oxmcp_vfs::{MountOptions, ToolForm, Vfs, apply_default_cache_dir, parse_mount};
use std::ffi::{CString, OsStr, OsString};
use std::path::{Path, PathBuf};
use tokio::runtime::Runtime;

const SYNOPSIS: &str = "\
oxmcp mount [--policy-command PROGRAM] [--policy-timeout SECONDS] [--request-timeout SECONDS] SERVER_URI MOUNTPOINT [--resource URI]... [--bearer-token-file PATH | --bearer-token-command PROGRAM] [TOOL FILTERS] [-- PROGRAM ARG...]
oxmcp mount [--policy-command PROGRAM] [--policy-timeout SECONDS] [--request-timeout SECONDS] MOUNTPOINT --server NAME URI [--resource URI]... [--bearer-token-env VAR | --bearer-token-file PATH | --bearer-token-command PROGRAM] [--request-timeout SECONDS] [TOOL FILTERS] [--command PROGRAM ARG...] [--server NAME URI ...]...";

fn usage() -> String {
    format!("{SYNOPSIS}\n\n{}", oxmcp_vfs::MOUNT_OPTIONS_HELP)
}

fn executable_interpreter(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    // The kernel reads 256 bytes and uses spaces and tabs as separators.
    if bytes.len() + 3 > 256
        || bytes
            .iter()
            .any(|byte| matches!(byte, b' ' | b'\t' | b'\n'))
        || !path.metadata().is_ok_and(|metadata| metadata.is_file())
    {
        return false;
    }
    let Ok(path) = CString::new(bytes) else {
        return false;
    };
    // SAFETY: path is a NUL-terminated string valid for the duration of the call.
    unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
}

fn resolve_bash(default: &Path, path: Option<&OsStr>) -> Option<PathBuf> {
    if executable_interpreter(default) {
        return Some(default.into());
    }
    path.into_iter()
        .flat_map(std::env::split_paths)
        .filter_map(|dir| std::path::absolute(dir.join("bash")).ok())
        .find(|candidate| executable_interpreter(candidate))
}

fn mount(args: &[OsString]) -> Result<bool> {
    let (mountpoint, mut servers, request_timeout, share_users) = parse_mount(args)?;
    anyhow::ensure!(
        share_users.is_none(),
        "mount sharing is supported only on macOS"
    );
    apply_default_cache_dir(&mut servers);
    ensure!(
        mountpoint.is_dir(),
        "mountpoint must be an existing directory"
    );
    let rt = Runtime::new()?;
    let helper = std::env::current_exe()?;
    let path = std::env::var_os("PATH");
    let mut options = MountOptions::posix(helper);
    if let ToolForm::Bash { interpreter, .. } = &mut options.tools
        && let Some(bash) = resolve_bash(interpreter, path.as_deref())
    {
        *interpreter = bash;
    }
    options.request_timeout = request_timeout;
    options.retry_failed = true;
    let (vfs, sessions) = rt.block_on(Vfs::connect(servers, options, None))?;
    let fs = fs::Mount::new(vfs, rt.handle().clone());
    let mounted = fuser::mount2(
        fs,
        mountpoint,
        &[
            MountOption::FSName("oxmcp".into()),
            MountOption::RO,
            MountOption::DefaultPermissions,
            MountOption::NoDev,
            MountOption::NoSuid,
            MountOption::Exec,
        ],
    );
    let stopped = rt.block_on(sessions.shutdown());
    mounted.context("mounting FUSE filesystem")?;
    stopped?;
    Ok(true)
}

/// Mount on Linux through FUSE, or serve a tool-helper command (`invoke`, `search`).
pub fn run() -> Result<bool> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let help = |flag: &OsString| flag == "--help" || flag == "-h";
    match args.as_slice() {
        [flag] if help(flag) => {
            println!("{}", usage());
            Ok(true)
        }
        [op, flag] if op == "mount" && help(flag) => {
            println!("{}", usage());
            Ok(true)
        }
        [op, rest @ ..] if op == "mount" => mount(rest),
        _ => oxmcp_tool::run_helper(&args),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn bash_resolution_prefers_executable_default_and_skips_non_executable_files() {
        let root = Path::new("/tmp").join(format!("oxmcp-bash-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let blocked = root.join("blocked");
        let usable = root.join("usable");
        let unrepresentable = root.join("has spaces");
        for dir in [&blocked, &usable, &unrepresentable] {
            fs::create_dir(dir).unwrap();
            let bash = dir.join("bash");
            fs::write(&bash, "").unwrap();
            let mode = if dir == &blocked { 0o644 } else { 0o755 };
            fs::set_permissions(bash, fs::Permissions::from_mode(mode)).unwrap();
        }
        let path = std::env::join_paths([&blocked, &unrepresentable, &usable]).unwrap();
        let default = usable.join("bash");
        let preferred = resolve_bash(&default, None);
        let fallback = resolve_bash(&blocked.join("bash"), Some(&path));
        let missing = resolve_bash(&blocked.join("bash"), None);
        fs::remove_dir_all(root).unwrap();
        assert_eq!(preferred.as_ref(), Some(&default));
        assert_eq!(fallback, Some(default));
        assert_eq!(missing, None);
    }
}
