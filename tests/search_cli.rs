// Modified in OxMCP.
#![cfg(unix)]

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{self, Command, Stdio};

#[test]
fn search_exits_cleanly_after_stdout_closes() {
    // One match fails at the final flush; thousands fail while matches are printed.
    for rows in [1, 4096] {
        let path = std::env::temp_dir().join(format!("oxmcp-search-{}-{rows}.sh", process::id()));
        let mut script = BufWriter::new(File::create_new(&path).unwrap());
        for row in 0..rows {
            writeln!(script, "#[\"tools/example-{row}\",\"example\",\"\"]").unwrap();
        }
        script.into_inner().unwrap();

        let (reader, writer) = UnixStream::pair().unwrap();
        drop(reader);
        let output = Command::new(env!("CARGO_BIN_EXE_oxmcp-tool"))
            .arg("search")
            .arg(&path)
            .arg("example")
            .stdout(Stdio::from(OwnedFd::from(writer)))
            .output();
        fs::remove_file(path).unwrap();

        let output = output.unwrap();
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{rows} rows: {output:?}"
        );
    }
}

#[test]
fn search_matches_all_terms_and_prints_descriptions() {
    let path = std::env::temp_dir().join(format!("oxmcp-search-terms-{}.sh", process::id()));
    let mut script = BufWriter::new(File::create_new(&path).unwrap());
    writeln!(
        script,
        "#[\"tools/lookup\",\"lookup the arguments\",\"Return the arguments\"]"
    )
    .unwrap();
    writeln!(script, "#[\"tools/echo\",\"echo lookup a value\",\"\"]").unwrap();
    script.into_inner().unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_oxmcp-tool"))
        .arg("search")
        .arg(&path)
        .arg("lookup")
        .arg("arguments")
        .output()
        .unwrap();
    fs::remove_file(path).unwrap();

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::str::from_utf8(&output.stdout).unwrap(),
        "tools/lookup\tReturn the arguments\n"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn session_answers_every_line_and_exits_at_eof() {
    let path = std::env::temp_dir().join(format!("oxmcp-session-{}.sh", process::id()));
    File::create_new(&path).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_oxmcp-tool"))
        .arg("session")
        .arg(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"not json\n-\n{}\n{\"a\":1}")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    fs::remove_file(path).unwrap();

    assert!(output.status.success(), "{output:?}");
    let bad = r#"{"ok":false,"error":"expected a JSON object: expected ident at line 1 column 2"}"#;
    let dash = r#"{"ok":false,"error":"expected a JSON object: EOF while parsing a value at line 1 column 1"}"#;
    let outside = r#"{"ok":false,"error":"tool is outside an NFS mount"}"#;
    assert_eq!(
        std::str::from_utf8(&output.stdout).unwrap(),
        format!("{bad}\n{dash}\n{outside}\n{outside}\n")
    );
}
