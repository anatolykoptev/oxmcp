// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
pub mod bm25;
mod protocol;

#[cfg(any(target_os = "linux", target_os = "macos", test))]
pub mod lookup;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{
    invoke_cli, invoke_from_file, session_cli, session_cli_with_spill, session_from_file,
};
#[cfg(any(target_os = "linux", target_os = "macos", test))]
mod mcp;
#[cfg(target_os = "macos")]
pub use mcp::Group;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod mounted;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use mounted::serve_route_cli;
#[cfg(target_os = "macos")]
pub use mounted::{serve_cli, serve_group_cli, shared_group, validate_name};
#[cfg(any(target_os = "macos", test))]
mod session;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{
    APPEND, Ioctls, NEXT, Prepared, RUN, RUN_EXT, Run, errno, invoke_cli, is_run, listxattr,
};

pub mod windows;

pub use protocol::{
    ByteBudget, FRAME, ProtocolError, RUN_CONTENT, RUN_FAILED, RUN_SUCCEEDED, RUN_TEXT, Request,
    read_request, write_result,
};
