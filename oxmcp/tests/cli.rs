// Modified in OxMCP.
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};

use serde_json::Value;

fn result_search(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oxmcp"))
        .arg("result-search")
        .args(args)
        .output()
        .unwrap()
}

fn saved(text: impl AsRef<[u8]>) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("result.txt");
    std::fs::write(&path, text).unwrap();
    let path = path.to_str().unwrap().to_owned();
    (dir, path)
}

fn found(args: &[&str]) -> String {
    let output = result_search(args);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn result_search_lowercases_across_buffer_boundaries_and_keeps_the_original_text() {
    let log = format!(
        "{}ОШИБКА подключения\nПодключения ошибка\n",
        "x".repeat(65535)
    );
    let (_dir, path) = saved(log);
    let output = found(&["--literal", &path, "ошибка", "ПОДКЛЮЧЕНИЯ"]);
    assert!(output.starts_with("lines=2 matches=2 phrase=1 shown=2 truncated=no\n1:..."));
    assert!(output.ends_with("ОШИБКА подключения\n2:Подключения ошибка\n"));
}

#[test]
fn result_search_counts_every_match_but_prints_only_the_limit() {
    let mut text = String::new();
    for row in 1..=5000 {
        let word = if row % 7 == 0 { "ERROR timeout" } else { "ok" };
        text.push_str(&format!("{row} {word}\n"));
    }
    let (_dir, path) = saved(&text);
    assert_eq!(
        found(&["--limit", "3", &path, "timeout", "error"]),
        "lines=5000 matches=714 phrase=0 shown=3 truncated=yes\n\
         7:7 ERROR timeout\n14:14 ERROR timeout\n21:21 ERROR timeout\n"
    );
    let all = found(&["--literal", &path, "timeout"]);
    assert!(all.starts_with("lines=5000 matches=714 phrase=714 shown=20 truncated=yes\n7:"));
    assert_eq!(all.lines().count(), 21);
    let all = found(&["--literal", &path, "timeout", "--limit=714"]);
    assert!(all.starts_with("lines=5000 matches=714 phrase=714 shown=714 truncated=no\n7:"));
    assert_eq!(all.lines().count(), 715);
    assert!(all.ends_with("\n4998:4998 ERROR timeout\n"));
}

#[test]
fn result_search_matches_reversed_terms_and_ranks_the_phrase_first() {
    let (_dir, path) = saved(
        "upstream timeout one\nunrelated\ntimeout upstream two\nTIMEOUT then Upstream\nonly timeout\n",
    );
    assert_eq!(
        found(&["--literal", &path, "timeout", "upstream"]),
        "lines=5 matches=3 phrase=1 shown=3 truncated=no\n\
         3:timeout upstream two\n1:upstream timeout one\n4:TIMEOUT then Upstream\n"
    );
    assert_eq!(
        found(&["--literal", &path, "UPSTREAM", "Timeout"]),
        "lines=5 matches=3 phrase=1 shown=3 truncated=no\n\
         1:upstream timeout one\n3:timeout upstream two\n4:TIMEOUT then Upstream\n"
    );
}

#[test]
fn result_search_flags_truncation_only_below_the_match_count() {
    let (_dir, path) = saved("a x\nb x\nc x\n");
    assert_eq!(
        found(&["--limit", "1", &path, "x"]),
        "lines=3 matches=3 phrase=3 shown=1 truncated=yes\n1:a x\n"
    );
    for limit in ["3", "4"] {
        assert_eq!(
            found(&["--limit", limit, &path, "x"]),
            "lines=3 matches=3 phrase=3 shown=3 truncated=no\n1:a x\n2:b x\n3:c x\n"
        );
    }
}

#[test]
fn result_search_finds_terms_across_read_boundaries_in_a_giant_line() {
    // The first term ends inside the second 64 KiB read, and the line is far longer than any read.
    let mut text = "x".repeat(64 * 1024 - 3).into_bytes();
    text.extend_from_slice(b"nEEdle");
    text.extend(std::iter::repeat_n(b'x', 16 * 1024 * 1024));
    text.extend_from_slice(b" HayStack \xc3\xa9");
    text.extend(std::iter::repeat_n(b'y', 16 * 1024 * 1024));
    text.extend_from_slice(b"\nneedle without the other term\n");
    let (_dir, path) = saved(&text);
    let out = found(&[&path, "haystack", "needle"]);
    let mut rows = out.lines();
    assert_eq!(
        rows.next().unwrap(),
        "lines=2 matches=1 phrase=0 shown=1 truncated=no"
    );
    let row = rows.next().unwrap();
    assert!(row.starts_with("1:...xxxx"), "{}", &row[..40]);
    assert!(row.ends_with("xxxx..."));
    assert!(row.contains("xxxnEEdlexxx"));
    assert!(row.len() < 512, "{} bytes", row.len());
    assert_eq!(rows.next(), None);
}

#[test]
fn result_search_treats_terms_as_literals_and_escapes_control_bytes() {
    let (_dir, path) = saved(
        b"a.b a*b\nacb\n[x] (y) --limit\nalpha beta\r\n\x1b[31mbeta\x1b[0m alpha\x00\nbeta alpha",
    );
    assert_eq!(
        found(&["--literal", &path, "a.b", "a*b"]),
        "lines=6 matches=1 phrase=1 shown=1 truncated=no\n1:a.b a*b\n"
    );
    assert_eq!(
        found(&["--literal", "--", &path, "[x]", "(y)", "--limit"]),
        "lines=6 matches=1 phrase=1 shown=1 truncated=no\n3:[x] (y) --limit\n"
    );
    assert_eq!(
        found(&["--literal", &path, "alpha", "beta"]),
        "lines=6 matches=3 phrase=1 shown=3 truncated=no\n\
         4:alpha beta\n5:\\u{1b}[31mbeta\\u{1b}[0m alpha\\u{0}\n6:beta alpha\n"
    );
    assert_eq!(
        found(&["--literal", &path, "nothing"]),
        "lines=6 matches=0 phrase=0 shown=0 truncated=no\n"
    );
}

#[test]
fn result_search_rejects_unsafe_input_with_a_clear_error() {
    let (dir, path) = saved("x\n");
    let dir = dir.path().to_str().unwrap();
    let path = path.as_str();
    for args in [
        &[path][..],
        &[path, ""],
        &[path, "a\nb"],
        &[path, "x", "--limit", "0"],
        &[path, "x", "--limit", "1001"],
        &[path, "x", "--limit", "+5"],
        &[path, "x", "--limit"],
        &[path, "x", "--limit=1", "--limit=2"],
        &[path, "x", "-x"],
        &[dir, "x"],
        &["/nonexistent/result", "x"],
    ] {
        let output = result_search(args);
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .starts_with("oxmcp: result-search: "),
            "{args:?}"
        );
    }
    assert!(found(&["--help"]).starts_with("oxmcp result-search [--limit N] [--] FILE TERM..."));
}

struct Session {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Session {
    fn start(args: &[&str], dir: Option<&Path>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oxmcp"));
        command
            .arg("result-search")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(dir) = dir {
            command.current_dir(dir);
        }
        let mut child = command.spawn().unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            input,
            output,
        }
    }

    fn open(path: &str) -> Self {
        Self::start(&["--session", path], None)
    }

    // Sends one request line and returns the one reply line, parsed.
    fn send(&mut self, request: impl AsRef<[u8]>) -> (String, Value) {
        self.input.write_all(request.as_ref()).unwrap();
        self.input.write_all(b"\n").unwrap();
        self.input.flush().unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        assert!(line.ends_with('\n'), "{line:?}");
        assert_eq!(line.matches('\n').count(), 1);
        let reply = serde_json::from_str(&line).unwrap();
        (line, reply)
    }

    fn ask(&mut self, terms: &[&str], limit: Option<usize>) -> String {
        let mut request = serde_json::json!({ "terms": terms });
        if let Some(limit) = limit {
            request["limit"] = limit.into();
        }
        let (line, reply) = self.send(request.to_string());
        assert!(line.starts_with(r#"{"ok":true,"result":"#), "{line}");
        assert_eq!(reply["ok"], true);
        reply["result"].as_str().unwrap().to_owned()
    }

    fn fail(&mut self, request: impl AsRef<[u8]>) -> String {
        let (line, reply) = self.send(request);
        assert!(line.starts_with(r#"{"ok":false,"error":"#), "{line}");
        reply["error"].as_str().unwrap().to_owned()
    }

    fn finish(mut self) {
        drop(self.input);
        let mut rest = String::new();
        self.output.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "");
        assert!(self.child.wait().unwrap().success());
    }
}

fn one_shot(path: &str, terms: &[&str], limit: Option<usize>) -> String {
    let limit = limit.map(|limit| limit.to_string());
    let mut args = Vec::new();
    if let Some(limit) = &limit {
        args.extend(["--limit", limit]);
    }
    args.extend(["--", path]);
    args.extend(terms);
    found(&args)
}

fn assert_same_as_one_shot(path: &str, queries: &[(&[&str], Option<usize>)]) {
    let mut session = Session::open(path);
    for (terms, limit) in queries {
        assert_eq!(
            session.ask(terms, *limit),
            one_shot(path, terms, *limit),
            "{terms:?} {limit:?}"
        );
    }
    session.finish();
}

fn tricky_text() -> Vec<u8> {
    let mut text = Vec::new();
    for row in 1..=3000 {
        let word = if row % 11 == 0 { "ERROR timeout" } else { "ok" };
        text.extend_from_slice(format!("{row} {word}\n").as_bytes());
    }
    text.extend_from_slice("Error: upstream TIMEOUT after 30s\n".as_bytes());
    text.extend_from_slice("timeout upstream (retry)\r\n".as_bytes());
    text.extend_from_slice("Straße STRASSE ẞ\n".as_bytes());
    text.extend_from_slice("Kelvin \u{212A} sign\n".as_bytes());
    text.extend_from_slice("\u{130}stanbul i\u{307}stanbul\n".as_bytes());
    text.extend_from_slice(b"caf\xc3 error \xe2\x82\n");
    text.extend_from_slice(b"\xe2\x82\xac euro \xff\xfe error\n");
    text.extend_from_slice("ОШИБКА подключения\nПодключения ошибка\n\n".as_bytes());
    text.extend_from_slice("x".repeat(200_000).as_bytes());
    text.extend_from_slice(b" needle error ");
    text.extend_from_slice("y".repeat(200_000).as_bytes());
    text.extend_from_slice(b"\nlast error timeout");
    text
}

#[test]
fn result_search_session_answers_exactly_like_the_one_shot_command() {
    let (_dir, path) = saved(tricky_text());
    let terms: &[&[&str]] = &[
        &["error"],
        &["upstream", "timeout"],
        &["TIMEOUT", "upstream"],
        &["error", "timeout"],
        &["timeout", "error"],
        &["ß"],
        &["ẞ"],
        &["strasse"],
        &["kelvin", "k"],
        &["i\u{307}"],
        &["\u{130}"],
        &["istanbul"],
        &["stan"],
        &["\u{307}"],
        &["er"],
        &["e"],
        &["ro"],
        &["rror ti"],
        &["ошибка", "подключения"],
        &["ПОДКЛЮЧЕНИЯ"],
        &["caf"],
        &["euro", "error"],
        &["needle", "error"],
        &["yyy"],
        &["last", "timeout"],
        &["(retry)"],
        &["never found anywhere"],
        &["zz", "error"],
    ];
    let mut queries = Vec::new();
    for terms in terms {
        for limit in [None, Some(1), Some(5), Some(1000)] {
            queries.push((*terms, limit));
        }
    }
    assert_same_as_one_shot(&path, &queries);
}

#[test]
fn result_search_session_matches_empty_files_and_unterminated_lines() {
    for text in ["", "\n", "\n\n", "a", "a\n", "a\n\nb"] {
        let (_dir, path) = saved(text);
        assert_same_as_one_shot(&path, &[(&["a"], None), (&["b", "a"], Some(1))]);
    }
}

#[test]
fn result_search_session_answers_a_file_beyond_the_index_bounds_like_the_one_shot_command() {
    let (_dir, lines) = saved("\n".repeat(4 * 1024 * 1024) + "an error\nerror again\n");
    assert_same_as_one_shot(
        &lines,
        &[
            (&["error"], None),
            (&["again", "error"], Some(1)),
            (&["x"], None),
        ],
    );
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut text = Vec::new();
    while text.len() < 12 * 1024 * 1024 {
        for _ in 0..60 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            text.push(b'a' + (state % 26) as u8);
        }
        text.push(b'\n');
    }
    text.extend_from_slice(b"needle in the end\n");
    let (_dir, varied) = saved(text);
    assert_same_as_one_shot(
        &varied,
        &[
            (&["needle"], None),
            (&["end", "the"], Some(3)),
            (&["qq"], Some(2)),
        ],
    );
}

#[test]
fn result_search_session_keeps_serving_its_snapshot_after_the_file_changes() {
    let (dir, path) = saved("alpha beta\nbeta alpha\n");
    let mut session = Session::open(&path);
    let before = session.ask(&["alpha"], None);
    assert_eq!(
        before,
        "lines=2 matches=2 phrase=2 shown=2 truncated=no\n1:alpha beta\n2:beta alpha\n"
    );
    std::fs::write(&path, "alpha only\n").unwrap();
    assert_eq!(session.ask(&["alpha"], None), before);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(session.ask(&["alpha"], None), before);
    session.finish();
    std::fs::write(dir.path().join("result.txt"), "alpha only\n").unwrap();
    let mut fresh = Session::open(&path);
    assert_eq!(
        fresh.ask(&["alpha"], None),
        "lines=1 matches=1 phrase=1 shown=1 truncated=no\n1:alpha only\n"
    );
    fresh.finish();
}

#[test]
fn result_search_session_answers_a_bad_request_and_serves_the_next_one() {
    let (_dir, path) = saved("alpha beta\n");
    let mut session = Session::open(&path);
    let seventeen = serde_json::json!({ "terms": vec!["x"; 17] }).to_string();
    let oversized = format!(r#"{{"terms":["{}"]}}"#, "x".repeat(30_000));
    let bad: [(&str, &str); 14] = [
        ("not json", "invalid JSON: "),
        ("", "invalid JSON: "),
        ("[1]", "expected a JSON object"),
        ("{}", "terms must be an array of strings"),
        (r#"{"terms":"alpha"}"#, "terms must be an array of strings"),
        (r#"{"terms":[1]}"#, "terms must be an array of strings"),
        (
            r#"{"terms":[]}"#,
            "expected between 1 and 16 terms; see oxmcp result-search --help",
        ),
        (
            seventeen.as_str(),
            "expected between 1 and 16 terms; see oxmcp result-search --help",
        ),
        (
            r#"{"terms":[""]}"#,
            "a term must be 1 to 256 bytes without control characters",
        ),
        (
            r#"{"terms":["a\nb"]}"#,
            "a term must be 1 to 256 bytes without control characters",
        ),
        (
            r#"{"terms":["alpha"],"limit":0}"#,
            "limit must be a whole number from 1 to 1000",
        ),
        (
            r#"{"terms":["alpha"],"limit":1.5}"#,
            "limit must be a whole number from 1 to 1000",
        ),
        (r#"{"terms":["alpha"],"extra":1}"#, "unknown field extra"),
        (oversized.as_str(), "request is over 25600 bytes"),
    ];
    for (request, error) in bad {
        let message = session.fail(request);
        assert!(message.starts_with(error), "{request:.40}: {message}");
        assert_eq!(
            session.ask(&["beta", "alpha"], Some(1)),
            "lines=1 matches=1 phrase=0 shown=1 truncated=no\n1:alpha beta\n"
        );
    }
    assert_eq!(
        session.fail(r#"{"terms":["alpha"],"limit":1001}"#),
        "limit must be a whole number from 1 to 1000"
    );
    session
        .input
        .write_all(b"{\"terms\":[\"beta\"]}\r\n")
        .unwrap();
    session.input.write_all(b"{\"terms\":[\"alpha\"]}").unwrap();
    drop(session.input);
    let mut rest = String::new();
    session.output.read_to_string(&mut rest).unwrap();
    assert_eq!(
        rest,
        [r#"{"ok":true,"result":"lines=1 matches=1 phrase=1 shown=1 truncated=no\n1:alpha beta\n"}"#; 2]
            .join("\n")
            + "\n"
    );
    assert!(session.child.wait().unwrap().success());
}

#[test]
fn result_search_session_opens_only_a_regular_file_within_the_snapshot_bound() {
    let (dir, path) = saved("x\n");
    let big = dir.path().join("big.txt");
    let file = std::fs::File::create(&big).unwrap();
    file.set_len((32 << 20) + 1).unwrap();
    let big = big.to_str().unwrap();
    let directory = dir.path().to_str().unwrap();
    for args in [
        &["--session"][..],
        &["--session", &path, "x"],
        &["--session", &path, &path],
        &["--session", "--limit", "3", &path],
        &["--session", "--session", &path],
        &["--session", directory],
        &["--session", "/nonexistent/result"],
        &["--session", big],
    ] {
        let output = result_search(args);
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .starts_with("oxmcp: result-search: "),
            "{args:?}"
        );
    }
    let message = String::from_utf8(result_search(&["--session", big]).stderr).unwrap();
    assert!(message.contains("larger than 32 MiB"), "{message}");
    assert!(found(&["--help"]).contains("--session"));
}

#[test]
fn result_search_session_takes_a_file_name_that_starts_with_a_dash() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("-odd.txt"), "alpha\n").unwrap();
    let mut session = Session::start(&["--session", "--", "-odd.txt"], Some(dir.path()));
    assert_eq!(
        session.ask(&["alpha"], None),
        "lines=1 matches=1 phrase=1 shown=1 truncated=no\n1:alpha\n"
    );
    session.finish();
}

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

#[test]
fn bm25_ranks_passages_without_changing_literal_search() {
    let filler = "common ".repeat(50);
    let (_dir, path) = saved(format!(
        "{filler}\n\nРедкий\ncommon answer\u{1b}here\n# {filler}"
    ));
    let result = found(&["--bm25", "--limit", "1", &path, "common", "РЕДКИЙ"]);
    assert_eq!(
        result,
        "passages=3 matches=3 shown=1\n3-4:Редкий common answer\\u{1b}here\n"
    );
    assert!(found(&[&path, "common", "РЕДКИЙ"]).contains("matches=0"));
    let mut session = Session::open(&path);
    let (_, reply) = session.send(r#"{"bm25":true,"terms":["common РЕДКИЙ"],"limit":1}"#);
    assert_eq!(reply["result"], result);
    assert_eq!(
        session.send(r#"{"bm25":"yes","terms":["x"]}"#).1["ok"],
        false
    );
    assert_eq!(session.ask(&["answer"], None), found(&[&path, "answer"]));
    session.finish();
}

#[test]
fn bm25_handles_utf8_boundaries_and_rejects_invalid_inputs() {
    let (_dir, path) = saved(format!("{}😀 ответ", "a".repeat(1499)));
    assert!(found(&["--bm25", &path, "ответ"]).contains("1-1:😀 ответ"));
    assert!(
        !result_search(&["--session", "--bm25", &path])
            .status
            .success()
    );
    let mut session = Session::open(&path);
    assert!(
        session
            .fail(r#"{"bm25":true,"terms":["..."]}"#)
            .contains("word")
    );
    assert_eq!(
        session.send(r#"{"bm25":true,"terms":["ответ"]}"#).1["ok"],
        true
    );
    session.finish();
    let (_dir, path) = saved([0xff]);
    let output = result_search(&["--bm25", &path, "word"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("UTF-8"));
}

#[cfg(target_os = "macos")]
mod local_http {
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    use super::*;

    const LIST: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    const CALL: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"do_stuff","arguments":{"value":"x"}}}"#;

    struct Local {
        child: Child,
        port: u16,
        token: String,
        started: std::path::PathBuf,
        requests: std::path::PathBuf,
        calls: std::path::PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Drop for Local {
        fn drop(&mut self) {
            let _ = Command::new("/bin/kill")
                .args(["-TERM", &self.child.id().to_string()])
                .status();
            let deadline = Instant::now() + Duration::from_secs(10);
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn script(path: &Path, body: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn python() -> std::path::PathBuf {
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
            .map(|dir| dir.join("python3"))
            .find(|path| path.is_absolute() && path.is_file())
            .unwrap_or_else(|| "/usr/bin/python3".into())
    }

    impl Local {
        fn start() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            // A dummy credential made only for this test.
            let token = format!(
                "t{}x{:x}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let helper = root.join("token.sh");
            script(&helper, &format!("printf '%s' '{token}'"));
            let started = root.join("started");
            let wrapper = root.join("backend.sh");
            script(
                &wrapper,
                &format!(": > '{}'\nexec \"$@\"", started.display()),
            );
            let cache = root.join("cache");
            std::fs::create_dir(&cache).unwrap();
            std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o700)).unwrap();
            let requests = root.join("requests");
            let calls = root.join("calls");
            let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let mut child = Command::new(env!("CARGO_BIN_EXE_oxmcp"))
                .args(["local", &port.to_string()])
                .arg(&helper)
                .arg(&cache)
                .args(["--idle-timeout", "30", "--server", "fixture", "--command"])
                .arg(&wrapper)
                .arg(python())
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../tests/mcp_server.py"
                ))
                .args(["--tools-only", "--request-log"])
                .arg(&requests)
                .arg("--call-log")
                .arg(&calls)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            while TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err() {
                assert!(child.try_wait().unwrap().is_none(), "oxmcp local exited");
                assert!(Instant::now() < deadline, "oxmcp local did not listen");
                std::thread::sleep(Duration::from_millis(50));
            }
            Self {
                child,
                port,
                token,
                started,
                requests,
                calls,
                _dir: dir,
            }
        }

        fn host(&self) -> String {
            format!("127.0.0.1:{}", self.port)
        }

        fn post(&self, headers: &[(&str, &str)], body: &str) -> (u16, String) {
            let mut request = String::from("POST /servers/fixture/mcp HTTP/1.1\r\n");
            for (name, value) in headers {
                request.push_str(&format!("{name}: {value}\r\n"));
            }
            request.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ));
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            let mut reply = String::new();
            let _ = stream.read_to_string(&mut reply);
            let status = reply
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or_else(|| panic!("no HTTP status in {reply:?}"));
            let body = reply.split_once("\r\n\r\n").map_or("", |(_, body)| body);
            (status, body.to_owned())
        }

        fn backend_untouched(&self) -> bool {
            !self.started.exists() && !self.requests.exists() && !self.calls.exists()
        }
    }

    #[test]
    fn rejected_requests_never_start_or_call_the_backend_and_a_valid_one_does() {
        let local = Local::start();
        let host = local.host();
        let host = host.as_str();
        let good = format!("Bearer {}", local.token);
        let good = good.as_str();
        let wrong = format!("Bearer {}x", local.token);
        let wrong = wrong.as_str();
        let mut same_length = local.token.clone();
        let last = same_length.pop().expect("the token is not empty");
        same_length.push(if last == 'x' { 'y' } else { 'x' });
        let same_length = format!("Bearer {same_length}");
        assert_eq!(same_length.len(), good.len());
        assert_ne!(same_length, good);
        let same_length = same_length.as_str();
        let bare = local.token.as_str();
        let named = format!("localhost:{}", local.port);
        let named = named.as_str();
        let cases = [
            ("missing bearer", vec![("Host", host)], 401),
            (
                "wrong bearer",
                vec![("Host", host), ("Authorization", wrong)],
                401,
            ),
            (
                "wrong bearer of the same length",
                vec![("Host", host), ("Authorization", same_length)],
                401,
            ),
            (
                "non-bearer scheme",
                vec![("Host", host), ("Authorization", bare)],
                401,
            ),
            (
                "duplicate authorization",
                vec![
                    ("Host", host),
                    ("Authorization", good),
                    ("Authorization", good),
                ],
                401,
            ),
            (
                "duplicate with a wrong value",
                vec![
                    ("Host", host),
                    ("Authorization", good),
                    ("Authorization", wrong),
                ],
                401,
            ),
            (
                "browser origin",
                vec![
                    ("Host", host),
                    ("Authorization", good),
                    ("Origin", "https://example.invalid"),
                ],
                403,
            ),
            (
                "wrong host",
                vec![("Host", "127.0.0.1:1"), ("Authorization", good)],
                403,
            ),
            (
                "localhost name",
                vec![("Host", named), ("Authorization", good)],
                403,
            ),
        ];
        for (name, headers, status) in cases {
            for body in [LIST, CALL] {
                let (code, reply) = local.post(&headers, body);
                assert_eq!(code, status, "{name}: {reply}");
                assert!(reply.is_empty(), "{name}: {reply}");
            }
        }
        assert!(
            local.backend_untouched(),
            "a rejected request reached the backend"
        );

        let headers = [("Host", host), ("Authorization", good)];
        let (code, reply) = local.post(&headers, LIST);
        assert_eq!(code, 200, "{reply}");
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert!(reply.get("error").is_none(), "{reply}");
        assert!(
            reply["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "do_stuff"),
            "{reply}"
        );
        assert!(local.started.exists());
        let (code, reply) = local.post(&headers, CALL);
        assert_eq!(code, 200, "{reply}");
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert!(reply.get("error").is_none(), "{reply}");
        assert_eq!(
            std::fs::read_to_string(&local.calls).unwrap().trim(),
            "do_stuff"
        );
    }
}

#[test]
fn result_search_prints_every_literal_hit_by_default_and_ranks_only_without_one() {
    let (_dir, path) = saved("alpha beta\nbeta alpha\nmore context\n");
    // Two hits: both lines, as --literal prints them, with no passage.
    let expected = "lines=3 matches=2 phrase=1 shown=2 truncated=no\n1:alpha beta\n2:beta alpha\n";
    assert_eq!(found(&[&path, "alpha", "beta"]), expected);
    assert_eq!(found(&["--literal", &path, "alpha", "beta"]), expected);
    let fallback = "lines=3 matches=0 phrase=0 shown=0 truncated=no\npassages=1 matches=1 shown=1\n1-3:alpha beta beta alpha more context\n";
    assert_eq!(found(&[&path, "alpha", "context"]), fallback);
    let mut session = Session::open(&path);
    assert_eq!(session.ask(&["alpha", "beta"], None), expected);
    assert_eq!(
        session.send(r#"{"terms":["alpha","beta"],"bm25":false}"#).1["result"],
        expected
    );
    assert_eq!(session.ask(&["alpha", "context"], None), fallback);
    // An explicit limit still selects literal lines only, with no fallback.
    assert_eq!(
        session.ask(&["alpha", "context"], Some(5)),
        "lines=3 matches=0 phrase=0 shown=0 truncated=no\n"
    );
    session.finish();
    assert_eq!(
        found(&["--limit", "1", &path, "alpha", "context"]),
        "lines=3 matches=0 phrase=0 shown=0 truncated=no\n"
    );
    let (_dir, path) = saved("...\n");
    assert_eq!(found(&[&path, "..."]), found(&["--literal", &path, "..."]));
    // A query with no word cannot be ranked, so the literal summary stands alone.
    assert_eq!(
        found(&["--", &path, "---"]),
        "lines=1 matches=0 phrase=0 shown=0 truncated=no\n"
    );
    assert!(
        !result_search(&["--bm25", "--literal", &path, "x"])
            .status
            .success()
    );
}

#[test]
fn result_search_default_is_bounded_and_counts_every_match() {
    let mut text = String::new();
    for row in 1..=100 {
        text.push_str(&format!("{row} hit\n"));
    }
    let (_dir, path) = saved(&text);
    let out = found(&[&path, "hit"]);
    assert!(out.starts_with("lines=100 matches=100 phrase=100 shown=20 truncated=yes\n1:1 hit\n"));
    assert_eq!(out.lines().count(), 21);
    assert_eq!(out, found(&["--literal", &path, "hit"]));
    let mut session = Session::open(&path);
    assert_eq!(session.ask(&["hit"], None), out);
    session.finish();
}

#[test]
fn result_search_streams_a_file_over_the_snapshot_bound_as_literal_lines() {
    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("big.txt");
    let mut file = std::fs::File::create(&big).unwrap();
    file.write_all(b"alpha one\nalpha two\n").unwrap();
    file.set_len((32 << 20) + 1).unwrap();
    drop(file);
    let big = big.to_str().unwrap();
    assert_eq!(
        found(&[big, "alpha"]),
        "lines=3 matches=2 phrase=2 shown=2 truncated=no\n1:alpha one\n2:alpha two\n"
    );
    // No ranked fallback: the file is too large for a snapshot.
    assert_eq!(
        found(&[big, "absent"]),
        "lines=3 matches=0 phrase=0 shown=0 truncated=no\n"
    );
}
