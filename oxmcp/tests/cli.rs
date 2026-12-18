// Modified in OxMCP.
use std::process::Command;

#[test]
fn version_flag_prints_the_package_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_oxmcp"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
#[cfg(target_os = "linux")]
fn mount_help_exits_successfully() {
    for flag in ["--help", "-h"] {
        let output = Command::new(env!("CARGO_BIN_EXE_oxmcp"))
            .args(["mount", flag])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert!(
            String::from_utf8(output.stdout).unwrap().starts_with(
                "oxmcp mount [--policy-command PROGRAM] [--policy-timeout SECONDS] [--request-timeout SECONDS] SERVER_URI MOUNTPOINT"
            )
        );
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn defer_serves_only_reviewed_instructions_without_forwarding_the_guide_call() {
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let text = "First line\nCheck permissions. ✓";
    let digest = format!("{:x}", Sha256::digest(text));
    for (method, instructions) in [
        ("initialize", text),
        ("server/discover", text),
        ("initialize", "Changed safety rules"),
        ("initialize", "collision"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("calls");
        let mut command = Command::new(env!("CARGO_BIN_EXE_oxmcp"));
        command
            .args([
                "defer",
                &digest,
                "Keep edits.",
                "--",
                "python3",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/mcp_server.py"),
                "--call-log",
            ])
            .arg(&log)
            .arg("--instructions");
        if instructions == "collision" {
            command.args([text, "--guide-collision"]);
        } else {
            command.arg(instructions);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut rpc = |id: Value, method: &str, params: Value| {
            writeln!(
                input,
                "{}",
                json!({"jsonrpc":"2.0","method":method,"params":params,"id":id})
            )
            .unwrap();
            let line = output.next()?.unwrap();
            let reply: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(reply["id"], id);
            Some(reply)
        };
        let init = rpc(
            json!(0),
            method,
            if method == "initialize" {
                json!({"protocolVersion":"2025-11-25"})
            } else {
                json!({})
            },
        )
        .unwrap();
        let page = rpc(json!("one"), "tools/list", json!({}));
        if instructions == "collision" {
            assert_eq!(page, None);
            let failed = child.wait_with_output().unwrap();
            assert!(!failed.status.success());
            assert!(
                String::from_utf8(failed.stderr)
                    .unwrap()
                    .contains("reserved tool oxmcp_guide")
            );
            continue;
        }
        let page = page.unwrap();
        assert_eq!(page["result"]["nextCursor"], "t2");
        assert_eq!(page["result"]["tools"][0]["name"], "do_stuff");
        if instructions == text {
            assert_eq!(
                init["result"]["instructions"],
                "Read oxmcp_guide first. Keep edits."
            );
            assert_eq!(page["result"]["tools"][1]["name"], "oxmcp_guide");
            let guide = rpc(
                json!(2),
                "tools/call",
                json!({"name":"oxmcp_guide","arguments":{}}),
            )
            .unwrap();
            assert_eq!(
                guide["result"].get("resultType").is_some(),
                method == "server/discover"
            );
            assert_eq!(
                guide["result"]["content"],
                json!([{"type":"text","text":text}])
            );
            let invalid = rpc(
                json!(3),
                "tools/call",
                json!({"name":"oxmcp_guide","arguments":{"extra":1}}),
            )
            .unwrap();
            assert_eq!(invalid["error"]["code"], -32602);
        } else {
            assert_eq!(init["result"]["instructions"], instructions);
            assert_eq!(page["result"]["tools"].as_array().unwrap().len(), 1);
        }
        let next = rpc(json!(4), "tools/list", json!({"cursor":"t2"})).unwrap();
        assert!(
            !next["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "oxmcp_guide")
        );
        let call = rpc(
            json!(5),
            "tools/call",
            json!({"name":"do_stuff","arguments":{"value":42}}),
        )
        .unwrap();
        assert_eq!(call["result"]["structuredContent"], json!({"value":42}));
        drop(input);
        assert!(child.wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(log).unwrap(), "do_stuff\n");
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod defer_session {
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::io::{BufRead, BufReader, Lines, Write};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
    use std::time::{Duration, Instant};

    const TEXT: &str = "Reviewed rules";
    const REMINDER: &str = "Read oxmcp_guide first. Keep edits.";
    const STUB: &str = r#"
import json, sys
mode, text, late = sys.argv[1:4]
def send(m): print(json.dumps({"jsonrpc": "2.0", **m}), flush=True)
def init(i): return {"id": i, "result": {"capabilities": {"tools": {}}, "instructions": text}}
def tools(i): return {"id": i, "result": {"tools": [{"name": "t"}]}}
msgs = (json.loads(line) for line in sys.stdin)
if mode in ("late", "refused"):
    discover, initialize = next(msgs), next(msgs)
    if mode == "late":
        send(init(initialize["id"]))
        body = {"capabilities": {"tools": {}}}
        if late == "same":
            body["instructions"] = text
        send({"id": discover["id"], "result": body})
    else:
        send({"id": initialize["id"], "error": {"code": -32603, "message": "no"}})
        send(init(discover["id"]))
    send(tools(next(msgs)["id"]))
else:
    send(init(next(msgs)["id"]))
    request = next(msgs)
    if mode == "cancel":
        assert next(msgs)["method"] == "notifications/cancelled"
    send(tools(str(request["id"]) if mode == "string-id" else request["id"]))
for _ in msgs:
    pass
"#;

    struct Proxy {
        child: Child,
        input: Option<ChildStdin>,
        output: Lines<BufReader<ChildStdout>>,
    }

    impl Drop for Proxy {
        fn drop(&mut self) {
            self.input.take();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl Proxy {
        fn start(server: &[&str]) -> Self {
            let digest = format!("{:x}", Sha256::digest(TEXT));
            let mut child = Command::new(env!("CARGO_BIN_EXE_oxmcp"))
                .args(["defer", &digest, "Keep edits.", "--"])
                .args(server)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            Self {
                input: child.stdin.take(),
                output: BufReader::new(child.stdout.take().unwrap()).lines(),
                child,
            }
        }

        fn stub(mode: &str, late: &str) -> Self {
            Self::start(&["python3", "-I", "-c", STUB, mode, TEXT, late])
        }

        fn write(&mut self, message: Value) {
            writeln!(self.input.as_mut().unwrap(), "{message}").unwrap();
        }

        fn send(&mut self, id: Value, method: &str, params: Value) {
            self.write(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        }

        fn read(&mut self) -> Value {
            serde_json::from_str(&self.output.next().unwrap().unwrap()).unwrap()
        }

        fn rpc(&mut self, id: Value, method: &str, params: Value) -> Value {
            self.send(id, method, params);
            self.read()
        }

        fn guide(&mut self, id: i64) -> Value {
            self.rpc(
                json!(id),
                "tools/call",
                json!({"name":"oxmcp_guide","arguments":{}}),
            )
        }
    }

    fn lists_guide(reply: &Value) -> bool {
        reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "oxmcp_guide")
    }

    #[test]
    fn late_discover_reply_does_not_replace_the_selected_initialize() {
        for late in ["same", "none"] {
            let mut proxy = Proxy::stub("late", late);
            proxy.send(json!(1), "server/discover", json!({}));
            proxy.send(json!(2), "initialize", json!({}));
            assert_eq!(proxy.read()["result"]["instructions"], REMINDER);
            let discover = proxy.read();
            assert_eq!(discover["result"]["instructions"] == TEXT, late == "same");
            assert!(lists_guide(&proxy.rpc(json!(3), "tools/list", json!({}))));
            let guide = proxy.guide(4);
            assert_eq!(guide["result"]["content"][0]["text"], TEXT);
            assert!(guide["result"].get("resultType").is_none());
        }
    }

    #[test]
    fn late_discover_reply_applies_after_initialize_is_refused() {
        let mut proxy = Proxy::stub("refused", "");
        proxy.send(json!(1), "server/discover", json!({}));
        proxy.send(json!(2), "initialize", json!({}));
        assert!(proxy.read()["error"].is_object());
        assert_eq!(proxy.read()["result"]["instructions"], REMINDER);
        assert!(lists_guide(&proxy.rpc(json!(3), "tools/list", json!({}))));
        assert_eq!(proxy.guide(4)["result"]["resultType"], "complete");
    }

    #[test]
    fn numeric_request_id_matches_a_string_reply() {
        let mut proxy = Proxy::stub("string-id", "");
        proxy.rpc(json!(1), "initialize", json!({}));
        let page = proxy.rpc(json!(2), "tools/list", json!({}));
        assert_eq!(page["id"], "2");
        assert!(lists_guide(&page));
    }

    #[test]
    fn cancelled_request_is_no_longer_tracked() {
        let mut proxy = Proxy::stub("cancel", "");
        proxy.rpc(json!(1), "initialize", json!({}));
        proxy.send(json!(2), "tools/list", json!({}));
        proxy.write(
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}),
        );
        let page = proxy.read();
        assert_eq!(page["id"], 2);
        assert!(!lists_guide(&page));
    }

    #[test]
    fn cancelling_a_string_id_keeps_the_numeric_request() {
        let mut proxy = Proxy::stub("cancel", "");
        proxy.rpc(json!(1), "initialize", json!({}));
        proxy.send(json!(2), "tools/list", json!({}));
        proxy.write(
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"2"}}),
        );
        assert!(lists_guide(&proxy.read()));
    }

    #[test]
    fn stubborn_server_is_stopped_after_client_eof() {
        for queued in [Some(2), Some(0), None] {
            let server = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/mcp_server.py");
            let mut proxy = Proxy::start(&["python3", server, "--stop-reading"]);
            proxy.rpc(
                json!(1),
                "initialize",
                json!({"protocolVersion":"2025-11-25"}),
            );
            proxy.rpc(json!(2), "tools/list", json!({}));
            if queued.is_some() {
                proxy.send(
                    json!(3),
                    "tools/call",
                    json!({"name":"stub","arguments":{"text":"x".repeat(1024*1024)}}),
                );
            }
            for id in 4..4 + queued.unwrap_or_default() {
                proxy.send(json!(id), "ping", json!({}));
            }
            proxy.input = None;
            let started = Instant::now();
            while proxy.child.try_wait().unwrap().is_none() {
                assert!(started.elapsed() < Duration::from_secs(15), "defer hung");
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(!proxy.child.wait().unwrap().success());
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "../src/defer/cleanup.rs"]
mod cleanup;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test(flavor = "current_thread")]
async fn relay_failure_retains_the_cause_and_any_termination_error() {
    for closed in [false, true] {
        for failed in [false, true] {
            let relay = async {
                if closed {
                    tokio::task::yield_now().await;
                }
                anyhow::bail!("relay failed")
            };
            let mut killed = false;
            let kill = async {
                killed = true;
                if failed {
                    return Err(std::io::Error::other("termination failed"));
                }
                Ok(())
            };
            let error = cleanup::drain(
                relay,
                async {
                    if !closed {
                        std::future::pending::<()>().await
                    }
                },
                kill,
            )
            .await
            .unwrap_err();
            assert!(killed);
            assert_eq!(error.root_cause().to_string(), "relay failed");
            assert_eq!(format!("{error:#}").contains("termination failed"), failed);
        }
    }
}
