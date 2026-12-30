// Modified in OxMCP.
use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use anyhow::{Result, bail};

const ROUTE: &str = "oxmcp serve --route [--select MEMBER POINTER]... TOOL_PATH...";

#[cfg(target_os = "macos")]
fn usage() -> String {
    format!(
        "oxmcp serve NAME TOOL_PATH\n{ROUTE}\noxmcp serve --group NAME [--select MEMBER POINTER]... TOOL_PATH TOOL_PATH..."
    )
}

/// Serve mounted tools as an MCP server on stdin and stdout.
pub fn run(args: &[OsString]) -> ExitCode {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        #[cfg(target_os = "linux")]
        let help = format!(
            "{ROUTE}\nUse absolute paths on a Linux FUSE mount started with --read-only-tools."
        );
        #[cfg(target_os = "macos")]
        let help = format!(
            "{}\nServe the mounted tool at TOOL_PATH as the MCP tool NAME on stdin and stdout.\n\
                            A group combines 2 to 8 read-only tools by filename. The mount applies policy to each call.",
            usage()
        );
        let help = writeln!(
            std::io::stdout().lock(),
            "{help}\n\
             --route exposes 1 to 8 read-only tools separately by filename, one call at a time.\n\
             --select returns one JSON field per named member, e.g. --select status /state."
        );
        return if help.is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    match serve(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // stderr can belong to a client that has gone; the exit status still reports the failure.
            let _ = writeln!(std::io::stderr().lock(), "oxmcp serve: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn serve(args: &[OsString]) -> Result<()> {
    if let [flag, paths @ ..] = args
        && flag == "--route"
    {
        return oxmcp_ioctl::serve_route_cli(
            paths,
            std::io::stdin().lock(),
            std::io::stdout().lock(),
        );
    }
    #[cfg(target_os = "linux")]
    bail!("{ROUTE}");
    #[cfg(target_os = "macos")]
    serve_named(args)
}

#[cfg(target_os = "macos")]
fn serve_named(args: &[OsString]) -> Result<()> {
    use std::path::Path;

    let (name, paths) = match args {
        [name, path] => (name, std::slice::from_ref(path)),
        [flag, name, paths @ ..] if flag == "--group" && paths.len() >= 2 => (name, paths),
        _ => bail!("{}", usage()),
    };
    let Some(name) = name.to_str() else {
        bail!("{}", usage());
    };
    oxmcp::validate_name(name)?;
    if paths.len() > 1 {
        return oxmcp_ioctl::serve_group_cli(
            name,
            paths,
            std::io::stdin().lock(),
            std::io::stdout().lock(),
        );
    }
    let path = Path::new(&paths[0]);
    anyhow::ensure!(
        path.is_absolute(),
        "TOOL_PATH must be an absolute path: the client chooses the working directory"
    );
    oxmcp_ioctl::serve_cli(
        name,
        path,
        std::io::stdin().lock(),
        std::io::stdout().lock(),
    )
}
