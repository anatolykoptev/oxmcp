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
