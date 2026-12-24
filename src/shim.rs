// Modified in OxMCP.
use std::ffi::OsString;

fn native_console(handle: std::os::windows::io::RawHandle) -> bool {
    let mut mode = 0;
    // SAFETY: the standard handle need not be a console. GetConsoleMode reports
    // failure for an invalid or non-console handle and writes at most one u32.
    unsafe { windows_sys::Win32::System::Console::GetConsoleMode(handle, &mut mode) != 0 }
}

pub(super) fn run(args: &[OsString]) -> anyhow::Result<std::process::ExitCode> {
    use std::io::{self, IsTerminal, Write};
    use std::os::windows::io::AsRawHandle;
    use std::process::ExitCode;

    use anyhow::{Context, bail};
    use oxmcp_ioctl::{windows::Client, write_result};
    use oxmcp_vfs::{Descriptor, ToolArgs, parse_tool_args, search_index, tool_input};

    // On Windows current_exe gets the loaded image path from GetModuleFileNameW.
    let client = Client::open(&std::env::current_exe()?)?;
    let descriptor =
        serde_json::from_slice(&client.describe()?).context("invalid mounted tool descriptor")?;
    // Rust stdout uses WriteConsoleW for a console and byte writes for redirected output.
    let mut out = io::stdout().lock();
    let success = match descriptor {
        Descriptor::Search {
            version: 1, index, ..
        } => {
            return Ok(if search_index(&index, args, out)? {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
        Descriptor::Tool {
            version: 1,
            help,
            default_stdin,
            options,
            fallback,
            ..
        } => {
            let stdin = io::stdin();
            let terminal = stdin.is_terminal();
            let parsed = match parse_tool_args(args, &default_stdin, &options, &fallback, terminal)
            {
                Ok(parsed) => parsed,
                Err(error) => {
                    let _ = writeln!(
                        io::stderr().lock(),
                        "{error}\nRun this tool with --help for usage."
                    );
                    return Ok(ExitCode::from(2));
                }
            };
            match parsed {
                ToolArgs::Help => {
                    out.write_all(help.as_bytes())?;
                    true
                }
                ToolArgs::Invoke {
                    pretty,
                    spill,
                    input,
                    prompt,
                } => {
                    if prompt {
                        let eof = if native_console(stdin.as_raw_handle()) {
                            "Ctrl-Z then Enter"
                        } else {
                            "Ctrl-D"
                        };
                        let _ = writeln!(
                            io::stderr().lock(),
                            "Expected a JSON object on stdin. Enter it and press {eof}, or use {{}} for a call with no arguments."
                        );
                    }
                    let (bytes, status) = client.invoke(&tool_input(&input)?)?;
                    write_result(&bytes, pretty, spill, status, &mut out, io::stderr().lock())?
                }
            }
        }
        _ => bail!("unsupported mounted tool descriptor version"),
    };
    out.flush()?;
    Ok(if success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
