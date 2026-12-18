// Modified in OxMCP.
use anyhow::Result;
use oxmcp_vfs::SHUTDOWN_GRACE;
use std::io;
use tokio::time::{Instant, timeout_at};

pub(super) async fn drain(
    relay: impl Future<Output = Result<()>>,
    eof: impl Future,
    kill: impl Future<Output = io::Result<()>>,
) -> Result<Option<Instant>> {
    tokio::pin!(relay);
    let (deadline, result) = tokio::select! {
        _ = eof => {
            let deadline = Instant::now() + SHUTDOWN_GRACE;
            // Only elapsed time maps to None, which triggers termination below.
            (deadline, timeout_at(deadline, relay).await.ok())
        }
        result = &mut relay => (Instant::now() + SHUTDOWN_GRACE, Some(result)),
    };
    match result {
        Some(Ok(())) => Ok(Some(deadline)),
        Some(Err(error)) => match kill.await {
            Ok(()) => Err(error),
            Err(cause) => Err(error.context(format!("terminating stdio server failed: {cause}"))),
        },
        None => {
            kill.await?;
            Ok(None)
        }
    }
}
