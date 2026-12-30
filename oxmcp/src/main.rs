// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod defer;
#[cfg(windows)]
mod diagnostics;
#[cfg(windows)]
mod fs;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod import;
#[cfg(windows)]
mod mount;
#[cfg(windows)]
mod reparse;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod result_search;
#[cfg(windows)]
mod security;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod serve;
#[cfg(windows)]
mod stop_pipe;

use std::ffi::OsString;
use std::process::ExitCode;

/// `--version` as the only argument prints the package version on every OS.
fn print_version_if_asked() -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == "--version") && args.next().is_none() {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return true;
    }
    false
}

fn main() -> ExitCode {
    if print_version_if_asked() {
        return ExitCode::SUCCESS;
    }
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    {
        // The preview reads no environment variable and starts nothing: it runs before either.
        if let [command, rest @ ..] = args.as_slice()
            && command == "import"
        {
            return import::run(rest);
        }
        if let [command, rest @ ..] = args.as_slice()
            && command == "result-search"
        {
            return result_search::run(rest);
        }
    }
    // Before any thread or child process exists: nothing spawned later may inherit the token.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    // SAFETY: first statement of main after a pure argv check: no thread or runtime exists yet.
    unsafe {
        oxmcp_vfs::take_token_env();
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let [command, rest @ ..] = args.as_slice()
        && command == "defer"
    {
        return defer::run(rest);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let [command, rest @ ..] = args.as_slice()
        && command == "serve"
    {
        return serve::run(rest);
    }
    #[cfg(windows)]
    if args.first().is_some_and(|command| command == "serve") {
        eprintln!("oxmcp serve: supported on macOS and Linux");
        return ExitCode::FAILURE;
    }
    // Debug builds only: lets the startup test prove which variables a child would inherit.
    #[cfg(debug_assertions)]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "__print-env-names")
    {
        for (name, _) in std::env::vars_os() {
            println!("{}", name.to_string_lossy());
        }
        return ExitCode::SUCCESS;
    }
    mount()
}

#[cfg(windows)]
fn mount() -> ExitCode {
    if diagnostics::install().is_err() {
        return ExitCode::FAILURE;
    }
    match mount::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            diagnostics::report_at_exit(format_args!("oxmcp: {error:#}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "macos")]
fn mount() -> ExitCode {
    match oxmcp::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            oxmcp::report_at_exit(format_args!("oxmcp: {error:#}"));
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
fn mount() -> ExitCode {
    use std::io::Write;

    match oxmcp::run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            // As a tool helper, stderr may share a pipe with stdout that the reader has closed.
            let _ = writeln!(std::io::stderr().lock(), "oxmcp: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn mount() -> ExitCode {
    eprintln!("oxmcp: supported on Linux, macOS and Windows");
    ExitCode::FAILURE
}
