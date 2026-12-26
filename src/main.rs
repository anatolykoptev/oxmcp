// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
use std::process::ExitCode;

#[cfg(windows)]
mod shim;

#[cfg(target_os = "macos")]
fn run_script(file: &std::path::Path, args: &[std::ffi::OsString]) -> anyhow::Result<ExitCode> {
    use anyhow::Context;
    use std::io::{IsTerminal, Read, Write};

    use oxmcp_vfs::{ToolArgs, parse_script, parse_tool_args};

    let mut bytes = Vec::new();
    let descriptor =
        std::fs::File::open(file).with_context(|| format!("opening {}", file.display()))?;
    (&descriptor)
        .take(oxmcp_vfs::MAX_TOOL_INPUT as u64)
        .read_to_end(&mut bytes)?;
    let script = parse_script(&bytes)?;
    let stdin = std::io::stdin().is_terminal();
    let parsed = parse_tool_args(
        args,
        &script.default_stdin,
        &script.options,
        &script.fallback,
        stdin,
    );
    let (pretty, spill, mut input, prompt) = match parsed {
        Ok(ToolArgs::Help) => {
            std::io::stdout().write_all(script.help.as_bytes())?;
            return Ok(ExitCode::SUCCESS);
        }
        Ok(ToolArgs::Invoke {
            pretty,
            spill,
            input,
            prompt,
        }) => (pretty, spill, input, prompt),
        Err(_)
            if matches!(args, [flag] if flag == "--session")
                && !script.options.contains_key("session")
                && !script
                    .input_schema
                    .as_ref()
                    .is_some_and(|schema| schema["properties"].get("session").is_some()) =>
        {
            oxmcp_ioctl::session_from_file(
                descriptor,
                std::io::stdin().lock(),
                std::io::stdout().lock(),
            )?;
            return Ok(ExitCode::SUCCESS);
        }
        Err(error) => {
            // A usage error exits 2, as the Bash script does.
            eprintln!("{error}\nRun this tool with --help for usage.");
            return Ok(ExitCode::from(2));
        }
    };
    if prompt {
        eprintln!(
            "Expected a JSON object on stdin. Enter it and press Ctrl-D, or use {{}} for a call with no arguments."
        );
    }
    if !spill {
        input.insert(0, "--no-spill".into());
    }
    if pretty {
        input.insert(0, "--pretty".into());
    }
    oxmcp_ioctl::invoke_cli(file, &input).map(exit_status)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exit_status(ok: bool) -> ExitCode {
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> ExitCode {
    use std::io::Write;

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let result = match args.as_slice() {
        #[cfg(target_os = "macos")]
        [op, file, rest @ ..] if op == "script" => run_script(std::path::Path::new(file), rest),
        _ => oxmcp_tool::run_helper(&args).map(exit_status),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            // stderr may share a pipe with stdout that the reader has closed.
            let _ = writeln!(std::io::stderr().lock(), "oxmcp: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn main() -> ExitCode {
    use std::io::Write;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        GetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
    };

    // Keep an unattended invocation from presenting hard-error or WER dialogs.
    unsafe { SetErrorMode(GetErrorMode() | SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match shim::run(&args) {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(std::io::stderr().lock(), "oxmcp: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn main() -> ExitCode {
    eprintln!("oxmcp: supported on Linux, macOS and Windows");
    ExitCode::FAILURE
}
