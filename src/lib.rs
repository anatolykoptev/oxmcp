#![cfg(any(target_os = "linux", target_os = "macos"))]
// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.

use std::ffi::OsString;
use std::path::Path;

use anyhow::{Result, bail};

const USAGE: &str = "\
oxmcp-tool invoke TOOL_PATH [--pretty] [--no-spill] [JSON_OBJECT | -]
oxmcp-tool search SEARCH_SCRIPT [--tools] [--resources] [--skills] [TERM...]";
#[cfg(target_os = "macos")]
const SESSION_USAGE: &str = "\noxmcp-tool session TOOL_PATH [--spill=false]";
#[cfg(not(target_os = "macos"))]
const SESSION_USAGE: &str = "";

#[cfg(target_os = "macos")]
fn session_spill(options: &[OsString]) -> Option<bool> {
    match options {
        [] => Some(true),
        [flag] if flag == "--spill=false" => Some(false),
        _ => None,
    }
}

/// Run the helper commands used by generated tool and search scripts.
pub fn run_helper(args: &[OsString]) -> Result<bool> {
    match args {
        [op, file, rest @ ..] if op == "invoke" => oxmcp_ioctl::invoke_cli(Path::new(file), rest),
        [op, file, rest @ ..] if op == "search" => oxmcp_vfs::search_script(Path::new(file), rest),
        #[cfg(target_os = "macos")]
        [op, file, rest @ ..] if op == "session" => {
            let Some(spill) = session_spill(rest) else {
                bail!("{USAGE}{SESSION_USAGE}")
            };
            oxmcp_ioctl::session_cli_with_spill(
                Path::new(file),
                spill,
                std::io::stdin().lock(),
                std::io::stdout().lock(),
            )?;
            Ok(true)
        }
        // Capability probe for mounts: exit 0 means `script` is supported. Older helpers
        // reject the unknown flag with a nonzero status.
        #[cfg(target_os = "macos")]
        [flag] if flag == oxmcp_vfs::SCRIPT_PROBE => Ok(true),
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{USAGE}{SESSION_USAGE}");
            Ok(true)
        }
        _ => bail!("{USAGE}{SESSION_USAGE}"),
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn session_accepts_only_an_explicit_spill_false() {
        let options = |args: &[&str]| args.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(session_spill(&options(&[])), Some(true));
        assert_eq!(session_spill(&options(&["--spill=false"])), Some(false));
        for rejected in [
            &["--spill=true"][..],
            &["--spill"],
            &["--no-spill"],
            &["--spill=false", "--spill=false"],
            &["--spill=false", "x"],
        ] {
            assert_eq!(session_spill(&options(rejected)), None, "{rejected:?}");
        }
        let args = options(&["session", "/tmp/tool", "--no-spill"]);
        let error = run_helper(&args).unwrap_err().to_string();
        assert!(error.ends_with("oxmcp-tool session TOOL_PATH [--spill=false]"));
    }
}
