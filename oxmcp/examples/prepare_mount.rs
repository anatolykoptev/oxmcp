//! Create the directory for scripts/mount using the same arguments as the mount.
use anyhow::{Context, Result};

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let path = oxmcp_vfs::parse_mountpoint(&args)?;
    std::fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))
}
