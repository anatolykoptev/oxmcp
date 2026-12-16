#![cfg(any(windows, target_os = "linux", target_os = "macos"))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

fn write(dir: &TempDir, name: &str, json: &str) -> PathBuf {
    let path = dir.path().join(name);
    fs::write(&path, json).unwrap();
    path
}

fn import(files: &[&Path]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oxmcp"));
    command.args(["import", "claude-code"]);
    for file in files {
        command.arg("--file").arg(file);
    }
    // The preview must not read these, and must not print them.
    command
        .env("TRACKER_TOKEN", "ENV-VALUE-SECRET")
        .env("OXMCP_BEARER_TOKEN", "ENV-VALUE-SECRET")
        .output()
        .unwrap()
}

fn everything(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_absent(output: &Output, secrets: &[&str]) {
    let text = everything(output);
    for secret in secrets {
        assert!(!text.contains(secret), "{secret} was printed:\n{text}");
    }
}

fn report(output: &Output) -> String {
    assert!(output.status.success(), "{}", everything(output));
    assert!(output.stderr.is_empty(), "{}", everything(output));
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn block<'a>(report: &'a str, header: &str) -> &'a str {
    let start = report
        .find(header)
        .unwrap_or_else(|| panic!("no entry {header} in\n{report}"));
    report[start..].split("\n\n").next().unwrap()
}

fn assert_line(block: &str, line: &str) {
    assert!(
        block.lines().any(|candidate| candidate == line),
        "no line {line:?} in\n{block}"
    );
}

fn assert_note(block: &str, fragment: &str) {
    assert!(
        block
            .lines()
            .any(|line| line.starts_with("  note: ") && line.contains(fragment)),
        "no note with {fragment:?} in\n{block}"
    );
}

#[test]
fn two_files_are_previewed_with_the_first_file_winning_a_name() {
    let dir = TempDir::new().unwrap();
    let project = write(
        &dir,
        "project.json",
        r#"{
          "mcpServers": {
            "docs": { "type": "http", "url": "https://docs.example.test/mcp" },
            "tracker": { "type": "http", "url": "https://tracker.example.test/mcp",
                         "headers": { "Authorization": "Bearer ${TRACKER_TOKEN}" } },
            "notes": { "type": "stdio", "command": "npx", "args": ["-y", "notes-mcp", "--token=ARG-SECRET"],
                       "env": { "NOTES_DIR": "ENV-VALUE-SECRET" } },
            "legacy": { "type": "sse", "url": "https://old.example.test/sse" },
            "gated": { "type": "http", "url": "https://gated.example.test/mcp",
                       "headersHelper": "helper-SECRET-name" },
            "broken": { "url": "https://nowhere.example.test/mcp" }
          },
          "projects": { "/one": {}, "/two": {} }
        }"#,
    );
    let user = write(
        &dir,
        "user.json",
        r#"{ "mcpServers": {
          "docs": { "type": "http", "url": "https://docs.example.test/v2/mcp" },
          "mirror": { "type": "http", "url": "https://DOCS.example.test:443/mcp/" }
        } }"#,
    );
    let output = import(&[&project, &user]);
    let report = report(&output);
    assert_absent(
        &output,
        &["ENV-VALUE-SECRET", "ARG-SECRET", "helper-SECRET-name"],
    );

    let docs = block(&report, "docs  file 1 (project.json)");
    assert_line(
        docs,
        "docs  file 1 (project.json)  http  https://docs.example.test/<path>",
    );
    assert_line(docs, "  status: importable");
    assert_line(
        docs,
        "  would mount: --server docs https://docs.example.test/<path>",
    );

    let shadowed = block(&report, "docs  file 2 (user.json)");
    assert_line(shadowed, "  status: shadowed");
    assert_note(shadowed, "shadowed by file 1");

    let mirror = block(&report, "mirror  file 2 (user.json)");
    assert_line(mirror, "  status: needs-review");
    assert_note(mirror, "same endpoint as \"docs\"");

    let tracker = block(&report, "tracker  file 1 (project.json)");
    assert_line(tracker, "  status: importable");
    assert_line(
        tracker,
        "  would mount: --server tracker https://tracker.example.test/<path> --bearer-token-env TRACKER_TOKEN",
    );
    assert_note(tracker, "Authorization uses ${TRACKER_TOKEN}");

    let notes = block(&report, "notes  file 1 (project.json)");
    assert_line(
        notes,
        "notes  file 1 (project.json)  stdio  npx [3 args not shown]",
    );
    assert_line(notes, "  status: unsupported");
    assert_note(notes, "env keys [NOTES_DIR]");
    assert_note(notes, "review the command before mounting");

    let legacy = block(&report, "legacy  file 1 (project.json)");
    assert_line(legacy, "  status: unsupported");
    assert_note(legacy, "sse is not an OxMCP transport");

    let gated = block(&report, "gated  file 1 (project.json)");
    assert_line(gated, "  status: unsupported");
    assert_note(gated, "headersHelper was not run");

    let broken = block(&report, "broken  file 1 (project.json)");
    assert_line(broken, "  status: invalid");
    assert_note(broken, "\"url\" without \"type\"");

    assert_line(
        &report,
        "ignored: 2 \"projects\" entries (only the top-level mcpServers is read)",
    );
    assert_line(
        &report,
        "summary: 8 entries: 2 importable, 1 needs-review, 3 unsupported, 1 invalid, 1 shadowed",
    );
}

#[test]
fn credentials_are_checked_and_never_printed() {
    let dir = TempDir::new().unwrap();
    let file = write(
        &dir,
        "mcp.json",
        r#"{ "mcpServers": {
          "literal": { "type": "http", "url": "https://api.example.test/mcp",
                       "headers": { "Authorization": "Bearer sk-LITERAL-SECRET", "X-API-Key": "HEADER-VALUE-SECRET" } },
          "plain": { "type": "http", "url": "http://api.example.test/mcp",
                     "headers": { "Authorization": "Bearer ${TRACKER_TOKEN}" } },
          "local": { "type": "http", "url": "http://127.0.0.1:8080/mcp",
                     "headers": { "Authorization": "Bearer ${TRACKER_TOKEN}" } },
          "userinfo": { "type": "http", "url": "https://user:PASSWORD-SECRET@api.example.test/p/PATH-SECRET?key=QUERY-SECRET" },
          "both": { "type": "http", "url": "https://user:PASSWORD-SECRET@api.example.test/mcp",
                    "headers": { "Authorization": "Bearer ${TRACKER_TOKEN}" } },
          "variable": { "type": "http", "url": "https://${HOST_NAME}/mcp?k=${API_KEY}" },
          "Tools": { "type": "http", "url": "https://tools.example.test/mcp" },
          "search": { "type": "http", "url": "https://api.example.test/mcp" }
        } }"#,
    );
    let output = import(&[&file]);
    let report = report(&output);
    assert_absent(
        &output,
        &[
            "sk-LITERAL-SECRET",
            "HEADER-VALUE-SECRET",
            "PASSWORD-SECRET",
            "PATH-SECRET",
            "QUERY-SECRET",
            "ENV-VALUE-SECRET",
        ],
    );

    let literal = block(&report, "literal  file 1 (mcp.json)");
    assert_line(literal, "  status: unsupported");
    assert_note(literal, "Authorization: <redacted, literal>");
    assert_note(literal, "header X-API-Key cannot be sent");
    let advice = if cfg!(windows) {
        "replace it with --bearer-token-command"
    } else {
        "replace it with a 0600 token file with --bearer-token-file"
    };
    assert_note(literal, advice);

    let plain = block(&report, "plain  file 1 (mcp.json)");
    assert_line(plain, "  status: invalid");
    assert_note(
        plain,
        "refuses to send a bearer token over plain http to api.example.test",
    );

    let local = block(&report, "local  file 1 (mcp.json)");
    assert_line(local, "  status: importable");
    assert_line(
        local,
        "  would mount: --server local http://127.0.0.1:8080/<path> --bearer-token-env TRACKER_TOKEN",
    );

    let userinfo = block(&report, "userinfo  file 1 (mcp.json)");
    assert_line(
        userinfo,
        "userinfo  file 1 (mcp.json)  http  https://api.example.test/<path>",
    );
    assert_line(userinfo, "  status: needs-review");
    assert_note(userinfo, "url contains credentials (not shown)");
    assert_note(userinfo, "url has a query (not shown)");

    let both = block(&report, "both  file 1 (mcp.json)");
    assert_line(both, "  status: invalid");
    assert_note(both, "cannot be combined with credentials");

    let variable = block(&report, "variable  file 1 (mcp.json)");
    assert_line(
        variable,
        "variable  file 1 (mcp.json)  http  https://<url with variables>",
    );
    assert_line(variable, "  status: needs-review");
    assert_note(
        variable,
        "url: variables HOST_NAME, API_KEY are not expanded by OxMCP",
    );

    let search = block(&report, "search  file 1 (mcp.json)");
    let mixed = block(&report, "Tools  file 1 (mcp.json)");
    let reserved = "reserved at the mount root; the mount publishes it under a ~server- prefix";
    if cfg!(windows) {
        assert_note(mixed, reserved);
        assert!(!search.contains(reserved));
    } else {
        assert!(!mixed.contains(reserved));
        assert_note(search, reserved);
    }
}

#[test]
fn what_a_named_mount_cannot_carry_or_would_not_mount_is_not_offered() {
    let dir = TempDir::new().unwrap();
    let file = write(
        &dir,
        "mcp.json",
        r#"{ "mcpServers": {
          "twice": { "type": "http", "url": "https://api.example.test/twice",
                     "headers": { "Authorization": "Bearer ${FIRST_TOKEN}", "authorization": "Bearer ${SECOND_TOKEN}" } },
          "--server": { "type": "http", "url": "https://api.example.test/flag" },
          "executable": { "type": "stdio", "command": "--server" },
          "emptyquery": { "type": "http", "url": "https://shared.example.test/mcp?" },
          "argument": { "type": "stdio", "command": "tool", "args": ["--server"] },
          "events": { "type": "sse", "url": "https://${HOST_NAME}/sse" },
          "gated": { "type": "http", "url": "https://shared.example.test/mcp", "headersHelper": "helper" },
          "open": { "type": "http", "url": "https://shared.example.test/mcp" }
        } }"#,
    );
    let report = report(&import(&[&file]));

    let twice = block(&report, "twice  file 1 (mcp.json)");
    assert_line(twice, "  status: invalid");
    assert_note(twice, "more than one Authorization header");
    assert!(!twice.contains("would mount"), "{twice}");
    assert!(!twice.contains("_TOKEN"), "{twice}");

    let flag = block(&report, "--server  file 1 (mcp.json)");
    assert_line(flag, "  status: unsupported");
    assert_note(flag, "the value --server cannot be passed");

    let executable = block(&report, "executable  file 1 (mcp.json)");
    assert_line(executable, "  status: unsupported");
    assert!(!executable.contains("would mount"));
    assert_line(
        block(&report, "emptyquery  file 1 (mcp.json)"),
        "  status: importable",
    );

    let argument = block(&report, "argument  file 1 (mcp.json)");
    assert_line(argument, "  status: unsupported");
    assert_note(argument, "the value --server cannot be passed");

    assert_line(
        block(&report, "events  file 1 (mcp.json)"),
        "events  file 1 (mcp.json)  sse  <url with variables>",
    );

    assert_line(
        block(&report, "gated  file 1 (mcp.json)"),
        "  status: unsupported",
    );
    let open = block(&report, "open  file 1 (mcp.json)");
    assert_line(open, "  status: importable");
    assert!(!open.contains("same endpoint"), "{open}");
}

#[cfg(unix)]
#[test]
fn the_preview_runs_nothing_and_connects_nowhere() {
    use std::io::ErrorKind;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let marker = dir.path().join("marker");
    let script = dir.path().join("write-marker");
    fs::write(
        &script,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let script = script.to_str().unwrap();
    let file = write(
        &dir,
        "mcp.json",
        &format!(
            r#"{{ "mcpServers": {{
              "local": {{ "type": "stdio", "command": "{script}" }},
              "open": {{ "type": "http", "url": "http://127.0.0.1:{port}/open" }},
              "remote": {{ "type": "http", "url": "http://127.0.0.1:{port}/mcp", "headersHelper": "{script}" }}
            }} }}"#
        ),
    );
    let report = report(&import(&[&file]));
    assert_line(
        block(&report, "open  file 1 (mcp.json)"),
        "  status: importable",
    );
    assert!(!marker.exists(), "a command from the config ran");
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        ErrorKind::WouldBlock,
        "the preview connected to a server"
    );
}

#[test]
fn bad_usage_and_bad_files_fail_without_echoing_their_content() {
    let dir = TempDir::new().unwrap();
    let broken = write(&dir, "broken.json", r#"{ "token": "JSON-SECRET" oops }"#);
    let array = write(&dir, "array.json", "[]");
    let wrong = write(&dir, "wrong.json", r#"{ "mcpServers": [] }"#);
    let missing = dir.path().join("missing.json");

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_oxmcp"))
            .arg("import")
            .args(args)
            .output()
            .unwrap()
    };
    for (args, message) in [
        (vec![], "expected a client"),
        (vec!["cursor"], "only claude-code is supported"),
        (vec!["claude-code"], "no file given"),
        (vec!["claude-code", "--file"], "--file requires a path"),
        (vec!["claude-code", "--all"], "unknown option"),
    ] {
        let output = run(&args);
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{args:?}: {}",
            everything(&output)
        );
    }

    for (path, message) in [
        (&broken, "is not valid JSON"),
        (&array, "no JSON object at the top level"),
        (&wrong, "mcpServers is not an object"),
        (&missing, "cannot read"),
        (&dir.path().to_path_buf(), "is not a regular file"),
    ] {
        let output = import(&[path]);
        assert!(!output.status.success(), "{message}");
        assert!(output.stdout.is_empty(), "{message}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{message}: {}",
            everything(&output)
        );
        assert_absent(&output, &["JSON-SECRET"]);
    }
}

#[test]
fn help_describes_the_command() {
    let output = Command::new(env!("CARGO_BIN_EXE_oxmcp"))
        .args(["import", "--help"])
        .output()
        .unwrap();
    assert!(report(&output).starts_with("oxmcp import claude-code --file PATH [--file PATH]..."));
}
