//! A restarted stateful HTTP server is reached again, and no tool call runs twice.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use oxmcp_vfs::{FsError, MountOptions, ROOT, Sessions, ToolOutput, ToolStatus, Vfs, parse_mount};
use serde_json::Map;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::time::timeout;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Fixture {
    child: Child,
}

impl Fixture {
    async fn start(port: u16, args: &[&str]) -> Self {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let mut child = Command::new("python3")
            .arg(script)
            .arg("--http")
            .args(["--port", &port.to_string()])
            .args(args)
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let reported = timeout(Duration::from_secs(10), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("fixture exited before reporting its port");
        assert_eq!(reported, port.to_string());
        Self { child }
    }

    async fn stop(mut self) {
        self.child.kill().await.unwrap();
    }
}

async fn mount(port: u16) -> (std::sync::Arc<Vfs>, Sessions, u64) {
    let args: [OsString; 2] = [
        format!("http://127.0.0.1:{port}/mcp").into(),
        "unused-mount".into(),
    ];
    let (_, servers, _, _) = parse_mount(&args).unwrap();
    let (vfs, sessions) = Vfs::connect(servers, MountOptions::posix("oxmcp-tool"), None)
        .await
        .unwrap();
    let view = vfs.view();
    let tools = vfs.lookup(&view, ROOT, "tools".as_ref()).unwrap().ino;
    let tool = vfs.lookup(&view, tools, "do_stuff".as_ref()).unwrap().ino;
    (vfs, sessions, tool)
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn read_only_tools_recheck_the_session_before_dispatch_after_http_expiry() {
    use oxmcp_vfs::OpenLimits;
    use std::future::pending;

    // Shared, legacy Bash and native mounts use the same read-only admission rule.
    for native in [None, Some(false), Some(true)] {
        for changed in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let calls = path(dir.path(), "calls");
            let writable = path(dir.path(), "writable");
            let port = free_port();
            let config = [
                "--session",
                "per-process",
                "--tools-only",
                "--call-log",
                calls.to_str().unwrap(),
                "--writable-lookup",
                writable.to_str().unwrap(),
            ];
            let first = Fixture::start(port, &config).await;
            let args: [OsString; 3] = [
                format!("http://127.0.0.1:{port}/mcp").into(),
                "unused-mount".into(),
                "--read-only-tools".into(),
            ];
            let (_, servers, _, _) = parse_mount(&args).unwrap();
            let (vfs, sessions) = match native {
                None => Vfs::connect_shared(servers, Duration::from_secs(12), pending()).await,
                Some(native) => {
                    Vfs::connect_macos(
                        servers,
                        MountOptions::posix("/opt/oxmcp-tool"),
                        OpenLimits {
                            handles: 64,
                            snapshot_bytes: 1024 * 1024,
                        },
                        pending(),
                        native,
                    )
                    .await
                }
            }
            .unwrap()
            .unwrap();
            let view = vfs.view();
            let tools = vfs.lookup(&view, ROOT, "tools".as_ref()).unwrap().ino;
            let tool = vfs.lookup(&view, tools, "lookup".as_ref()).unwrap().ino;
            assert!(call(&vfs, tool).await);
            first.stop().await;
            if changed {
                std::fs::write(&writable, "").unwrap();
            }
            let second = Fixture::start(port, &config).await;
            // A refused POST must not be replayed on the replacement session.
            // The following lease reconnects even if the SDK worker stayed alive.
            assert!(!call(&vfs, tool).await);
            assert_eq!(lines(&calls), ["lookup"]);
            assert_eq!(call(&vfs, tool).await, !changed);
            assert_eq!(lines(&calls).len(), if changed { 1 } else { 2 });
            sessions.shutdown().await.unwrap();
            second.stop().await;
        }
    }
}

async fn invoke(vfs: &Vfs, tool: u64) -> Result<ToolOutput, FsError> {
    let view = vfs.view();
    let fh = vfs.open(&view, tool).await.unwrap().fh;
    let outcome = timeout(
        Duration::from_secs(20),
        vfs.invoke(&view, tool, fh, Map::new()),
    )
    .await
    .expect("call hung");
    vfs.release(tool, fh);
    outcome
}

/// Call a tool once; true when the server's answer came back as a result.
async fn call(vfs: &Vfs, tool: u64) -> bool {
    match invoke(vfs, tool).await {
        Ok(out) => {
            eprintln!(
                "call: {:?} {}",
                out.status,
                String::from_utf8_lossy(&out.bytes)
            );
            out.status == ToolStatus::Json
        }
        Err(error) => {
            eprintln!("call: {error:?}");
            false
        }
    }
}

fn lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

fn count(log: &[String], method: &str) -> usize {
    log.iter().filter(|line| *line == method).count()
}

fn path(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

#[tokio::test]
async fn expired_session_is_reinitialised_and_the_call_runs_once() {
    let dir = tempfile::tempdir().unwrap();
    let calls = path(dir.path(), "calls");
    let (log1, log2) = (path(dir.path(), "requests1"), path(dir.path(), "requests2"));
    let port = free_port();
    let args = |log: &Path| {
        vec![
            "--session".to_owned(),
            "per-process".to_owned(),
            "--call-log".to_owned(),
            calls.to_str().unwrap().to_owned(),
            "--request-log".to_owned(),
            log.to_str().unwrap().to_owned(),
        ]
    };
    let first = args(&log1);
    let first_refs: Vec<&str> = first.iter().map(String::as_str).collect();
    let fixture = Fixture::start(port, &first_refs).await;
    let (vfs, _sessions, tool) = mount(port).await;
    assert!(call(&vfs, tool).await);
    fixture.stop().await;

    let second = args(&log2);
    let second_refs: Vec<&str> = second.iter().map(String::as_str).collect();
    let _fixture = Fixture::start(port, &second_refs).await;
    assert!(!call(&vfs, tool).await, "expired session must fail closed");
    assert_eq!(lines(&calls), ["do_stuff"]);
    let second_call = call(&vfs, tool).await;
    assert!(
        second_call,
        "Session expired: the restarted server was not re-initialised"
    );

    assert_eq!(lines(&calls), ["do_stuff", "do_stuff"]);
    let requests = lines(&log2);
    assert_eq!(count(&requests, "initialize"), 1, "{requests:?}");
    assert_eq!(count(&requests, "tools/call"), 1, "{requests:?}");
    assert_eq!(count(&requests, "tools/list"), 2, "{requests:?}");
}

#[tokio::test]
async fn recovery_refuses_an_unknown_version_before_acknowledging_or_calling() {
    let dir = tempfile::tempdir().unwrap();
    let requests = path(dir.path(), "requests");
    let port = free_port();
    let first = Fixture::start(port, &["--session", "per-process"]).await;
    let (vfs, _sessions, tool) = mount(port).await;
    assert!(call(&vfs, tool).await);
    first.stop().await;

    let _second = Fixture::start(
        port,
        &[
            "--session",
            "per-process",
            "--protocol-ceiling",
            "2024-01-01",
            "--request-log",
            requests.to_str().unwrap(),
        ],
    )
    .await;
    assert!(!call(&vfs, tool).await, "the old session expired");
    assert!(!call(&vfs, tool).await, "the new version is unknown");
    let log = lines(&requests);
    assert_eq!(count(&log, "initialize"), 1, "{log:?}");
    assert_eq!(count(&log, "notifications/initialized"), 0, "{log:?}");
    assert_eq!(count(&log, "tools/call"), 0, "{log:?}");
}

async fn broken_stream_runs_once(drop_mode: &str) {
    let dir = tempfile::tempdir().unwrap();
    let calls = path(dir.path(), "calls");
    let requests = path(dir.path(), "requests");
    let port = free_port();
    let _fixture = Fixture::start(
        port,
        &[
            "--session",
            "per-process",
            "--drop-after-dispatch",
            drop_mode,
            "--expire-session-after-drop",
            "--call-log",
            calls.to_str().unwrap(),
            "--request-log",
            requests.to_str().unwrap(),
        ],
    )
    .await;
    let (vfs, _sessions, tool) = mount(port).await;

    let dropped = invoke(&vfs, tool).await.unwrap();
    assert_eq!(dropped.status, ToolStatus::Error, "{drop_mode}");
    let error: serde_json::Value = serde_json::from_slice(&dropped.bytes).unwrap();
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .ends_with("tool outcome unknown; verify the operation before retrying"),
        "{drop_mode}: {error}"
    );
    assert_eq!(lines(&calls), ["do_stuff"], "{drop_mode}");

    assert!(
        call(&vfs, tool).await,
        "{drop_mode}: the next call must succeed"
    );
    assert_eq!(
        lines(&calls),
        ["do_stuff", "do_stuff"],
        "{drop_mode}: a call was replayed"
    );
    let log = lines(&requests);
    assert_eq!(count(&log, "tools/call"), 2, "{drop_mode}: {log:?}");
    assert_eq!(count(&log, "initialize"), 2, "{drop_mode}: {log:?}");
}

#[tokio::test]
async fn a_call_whose_stream_broke_before_the_session_expired_runs_once() {
    broken_stream_runs_once("sse").await;
    broken_stream_runs_once("reset").await;
}

#[tokio::test]
async fn a_call_whose_resume_get_was_refused_runs_once() {
    let dir = tempfile::tempdir().unwrap();
    let calls = path(dir.path(), "calls");
    let requests = path(dir.path(), "requests");
    let port = free_port();
    let _fixture = Fixture::start(
        port,
        &[
            "--session",
            "per-process",
            "--drop-after-dispatch",
            "sse-id",
            "--expire-session-after-drop",
            "--call-log",
            calls.to_str().unwrap(),
            "--request-log",
            requests.to_str().unwrap(),
        ],
    )
    .await;
    let (vfs, _sessions, tool) = mount(port).await;

    assert!(!call(&vfs, tool).await, "the interrupted call must fail");
    assert_eq!(lines(&calls), ["do_stuff"]);
    let log = lines(&requests);
    assert_eq!(count(&log, "GET Last-Event-ID 404"), 1, "{log:?}");
    assert_eq!(count(&log, "initialize"), 1, "{log:?}");

    assert!(call(&vfs, tool).await, "the next call must succeed");
    assert_eq!(
        lines(&calls),
        ["do_stuff", "do_stuff"],
        "a call was replayed"
    );
    let log = lines(&requests);
    assert_eq!(count(&log, "tools/call"), 2, "{log:?}");
}

#[tokio::test]
async fn a_call_refused_while_the_server_is_down_fails_alone() {
    let dir = tempfile::tempdir().unwrap();
    let calls = path(dir.path(), "calls");
    let args = ["--call-log", calls.to_str().unwrap()];
    let port = free_port();
    let fixture = Fixture::start(port, &args).await;
    let (vfs, _sessions, tool) = mount(port).await;
    fixture.stop().await;

    assert!(!call(&vfs, tool).await);
    let _fixture = Fixture::start(port, &args).await;
    assert!(call(&vfs, tool).await);
    assert_eq!(lines(&calls), ["do_stuff"]);
}
