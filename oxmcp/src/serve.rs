// Modified in OxMCP.
use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Result, bail, ensure};

const USAGE: &str = "oxmcp serve NAME TOOL_PATH\noxmcp serve --route TOOL_PATH TOOL_PATH...\noxmcp serve --group NAME [--select MEMBER POINTER]... TOOL_PATH TOOL_PATH...";

/// Runs `oxmcp serve ARGS`: a stdio MCP server for the one mounted tool at TOOL_PATH.
pub fn run(args: &[OsString]) -> ExitCode {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        let help = writeln!(
            std::io::stdout().lock(),
            "{USAGE}\nServe the mounted tool at TOOL_PATH as the MCP tool NAME on stdin and stdout.\n\
             --route exposes 2 to 8 read-only tools separately by filename, one call at a time.\n\
             A group combines 2 to 8 read-only tools by filename. The mount applies policy to each call.\n\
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
        ensure!((2..=8).contains(&paths.len()), "{USAGE}");
        for path in paths {
            let name = Path::new(path).file_name().and_then(|s| s.to_str());
            oxmcp::validate_name(name.unwrap_or_default())?;
        }
        return oxmcp_ioctl::serve_route_cli(
            paths,
            std::io::stdin().lock(),
            std::io::stdout().lock(),
        );
    }
    let (name, paths) = match args {
        [name, path] => (name, std::slice::from_ref(path)),
        [flag, name, paths @ ..] if flag == "--group" && paths.len() >= 2 => (name, paths),
        _ => bail!("{USAGE}"),
    };
    let Some(name) = name.to_str() else {
        bail!("{USAGE}");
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
    ensure!(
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
