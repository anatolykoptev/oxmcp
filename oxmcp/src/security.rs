// Modified in OxMCP.
use std::io;
use std::os::windows::io::{FromRawHandle, OwnedHandle};

use anyhow::{Context, Result};
pub(crate) use oxmcp_ioctl::windows::security::check;
use oxmcp_ioctl::windows::security::user_descriptor;

pub fn for_current_user() -> Result<Vec<u8>> {
    // OWNER RIGHTS replaces the owner's implicit WRITE_DAC permission.
    user_descriptor(|sid| format!("O:{sid}G:{sid}D:P(A;;FRFX;;;OW)(A;;FRFX;;;{sid})(A;;FR;;;SY)"))
        .context("building the volume security descriptor")
}

pub fn for_stop_pipe() -> Result<Vec<u8>> {
    user_descriptor(|sid| format!("D:P(A;;GRGW;;;{sid})"))
        .context("building the stop pipe security descriptor")
}

pub fn owned_handle(handle: windows_sys::Win32::Foundation::HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Only APIs returning a newly owned handle or NULL use this helper.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}
