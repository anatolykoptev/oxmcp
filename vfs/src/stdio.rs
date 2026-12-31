// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
#[cfg(unix)]
pub(crate) mod process_group;
#[cfg(any(windows, test))]
pub(crate) mod windows;
#[cfg(any(windows, target_os = "macos", test))]
mod write_order;

use std::io;
use std::process::Stdio;
use std::time::Duration;

/// Time allowed for a stdio server to finish after its input closes.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

use rmcp::model::{ClientJsonRpcMessage, ServerJsonRpcMessage};
#[cfg(any(windows, target_os = "macos"))]
use rmcp::model::{ClientNotification, GetExtensions};
use rmcp::service::{RoleClient, ServiceRole};
use rmcp::transport::{Transport, async_rw::AsyncRwTransport};
use serde_json::Value;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::catalog_result::CatalogRequests;

#[cfg(any(windows, target_os = "macos"))]
pub(crate) use write_order::{RequestWrite, SkipWrite, SkippedWrite};

/// Use the SDK's bounded newline transport with a raw result type so request
/// correlation can select the decoder before the SDK interprets the response.
#[derive(Clone, Copy, Debug)]
struct RawClient;

impl ServiceRole for RawClient {
    type Req = <RoleClient as ServiceRole>::Req;
    type Resp = <RoleClient as ServiceRole>::Resp;
    type Not = <RoleClient as ServiceRole>::Not;
    type PeerReq = <RoleClient as ServiceRole>::PeerReq;
    type PeerResp = Value;
    type PeerNot = <RoleClient as ServiceRole>::PeerNot;
    type InitializeError = <RoleClient as ServiceRole>::InitializeError;
    type Info = <RoleClient as ServiceRole>::Info;
    type PeerInfo = <RoleClient as ServiceRole>::PeerInfo;
    const IS_CLIENT: bool = true;
}

pub(crate) struct StdioTransport {
    #[cfg(unix)]
    group: Option<process_group::ProcessGroup>,
    child: Child,
    transport: AsyncRwTransport<RawClient, ChildStdout, ChildStdin>,
    catalog: CatalogRequests,
    #[cfg(windows)]
    job: windows::job::Job,
    #[cfg(any(windows, target_os = "macos"))]
    write_order: write_order::WriteOrder,
}

impl StdioTransport {
    /// On Unix the server gets a process group of its own, which closing kills whole, on macOS
    /// always and elsewhere only when `idle_stop` says the mount may stop it for being idle.
    pub(crate) fn spawn(mut command: Command, idle_stop: bool) -> io::Result<Self> {
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        #[cfg(windows)]
        let (mut child, job) = windows::job::Job::spawn(&mut command)?;
        #[cfg(windows)]
        let _ = idle_stop;
        #[cfg(unix)]
        let grouped = idle_stop || cfg!(target_os = "macos");
        #[cfg(unix)]
        if grouped {
            command.process_group(0).kill_on_drop(true);
        }
        #[cfg(not(windows))]
        let mut child = command.spawn()?;
        #[cfg(unix)]
        let group = grouped
            .then(|| process_group::ProcessGroup::new(child.id().expect("new child has a PID")));
        let stdout = child.stdout.take().expect("piped child stdout");
        let stdin = child.stdin.take().expect("piped child stdin");
        Ok(Self {
            child,
            transport: AsyncRwTransport::new(stdout, stdin),
            catalog: CatalogRequests::default(),
            #[cfg(windows)]
            job,
            #[cfg(unix)]
            group,
            #[cfg(any(windows, target_os = "macos"))]
            write_order: write_order::WriteOrder::new(),
        })
    }

    pub(crate) fn idle_guard(&self) -> IdleGuard {
        IdleGuard {
            #[cfg(target_os = "macos")]
            group: self.child.id().map(|pid| pid as libc::pid_t),
        }
    }
}

/// What can forbid an idle stop of a stdio server: on macOS, an application that runs in the
/// server's process group.
#[derive(Default)]
pub(crate) struct IdleGuard {
    #[cfg(target_os = "macos")]
    group: Option<libc::pid_t>,
}

impl IdleGuard {
    /// Why the server must keep running, if it must. A group that cannot be listed holds too.
    pub(crate) fn held(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            let group = self.group?;
            match process_group::app_bundle_member(group) {
                Ok(None) => None,
                Ok(Some(executable)) => Some(
                    executable
                        .ancestors()
                        .find(|path| path.extension().is_some_and(|extension| extension == "app"))
                        .and_then(std::path::Path::file_name)
                        .map_or_else(
                            || executable.display().to_string(),
                            |bundle| bundle.to_string_lossy().into_owned(),
                        ),
                ),
                Err(error) => Some(format!("cannot list the process group: {error}")),
            }
        }
        #[cfg(not(target_os = "macos"))]
        None
    }
}

impl Transport<RoleClient> for StdioTransport {
    type Error = io::Error;

    fn send(
        &mut self,
        message: ClientJsonRpcMessage,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        self.catalog.sent(&message);
        #[cfg(any(windows, target_os = "macos"))]
        {
            if matches!(&message, ClientJsonRpcMessage::Notification(not)
                if matches!(&not.notification, ClientNotification::CancelledNotification(cancel)
                    if cancel.extensions.get::<SkippedWrite>().is_some()))
            {
                return futures::future::Either::Left(std::future::ready(Ok(())));
            }
            let request = match &message {
                ClientJsonRpcMessage::Request(request) => {
                    request.request.extensions().get::<RequestWrite>().cloned()
                }
                _ => None,
            };
            futures::future::Either::Right(
                self.write_order
                    .queue(request, self.transport.send(message)),
            )
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        self.transport.send(message)
    }

    async fn receive(&mut self) -> Option<ServerJsonRpcMessage> {
        while let Some(message) = self.transport.receive().await {
            match self.catalog.decode(message) {
                Ok(message) => return Some(message),
                Err(error) => {
                    crate::report(format_args!("decoding stdio response: {error}"));
                }
            }
        }
        None
    }

    #[cfg(windows)]
    async fn close(&mut self) -> io::Result<()> {
        self.write_order.close();
        let graceful = async {
            self.transport.close().await?;
            self.child.wait().await
        };
        match tokio::time::timeout(SHUTDOWN_GRACE, graceful).await {
            Ok(status) => status.map(|_| ()),
            Err(_) => {
                self.job.terminate()?;
                self.child.wait().await.map(|_| ())
            }
        }
    }

    #[cfg(unix)]
    async fn close(&mut self) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        self.write_order.close();
        let graceful = async {
            self.transport.close().await?;
            match &self.group {
                Some(group) => group.wait_for_exit().await,
                None => self.child.wait().await.map(|_| ()),
            }
        };
        let outcome = tokio::time::timeout(SHUTDOWN_GRACE, graceful).await;
        if let Some(group) = &mut self.group {
            group.terminate();
        }
        let kill = if matches!(outcome, Ok(Ok(()))) {
            Ok(())
        } else {
            self.child.start_kill()
        };
        let status = tokio::time::timeout(Duration::from_secs(1), self.child.wait())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "reaping stdio server timed out"))?
            .map(|_| ());
        match outcome {
            Ok(result) => result.and(kill).and(status),
            Err(_) => kill.and(status),
        }
    }
}
