// Modified in OxMCP.
use std::io;

pub(super) fn relay_error(error: anyhow::Error, cleanup: io::Result<()>) -> anyhow::Error {
    match cleanup {
        Ok(()) => error,
        Err(cause) => error.context(format!("terminating stdio server failed: {cause}")),
    }
}
