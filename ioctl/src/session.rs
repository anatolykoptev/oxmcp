// Modified in OxMCP.
use std::io::{BufRead, Write};

use anyhow::{Context, Result, bail};
use oxmcp_vfs::MAX_TOOL_INPUT;
use serde_json::{Map, Value};

use crate::protocol::{RUN_TEXT, Request, Saved, Search, read_request, write_result_searching};

// The session accepts untrusted JSON lines. MCP requests already came from an object.
fn render_with_search<Call>(
    call: &mut Call,
    request: &[u8],
    search: Option<Search>,
    spill: bool,
) -> Result<(Vec<u8>, bool, Saved)>
where
    Call: FnMut(&[u8]) -> Result<(Vec<u8>, i32)>,
{
    serde_json::from_slice::<Map<String, Value>>(request).context("expected a JSON object")?;
    let (bytes, status) = call(request)?;
    let (out, saved) = render_with_spill(&bytes, status, search, spill)?;
    let json = status != RUN_TEXT && serde_json::from_slice::<serde::de::IgnoredAny>(&out).is_ok();
    Ok((out, json, saved))
}

// The saved files stay the caller's until the rendered text has been delivered.
pub(crate) fn render_result(
    bytes: &[u8],
    status: i32,
    search: Option<Search>,
) -> Result<(Vec<u8>, Saved)> {
    render_with_spill(bytes, status, search, true)
}

// Without `spill`, a large result stays inline and no file is written.
fn render_with_spill(
    bytes: &[u8],
    status: i32,
    search: Option<Search>,
    spill: bool,
) -> Result<(Vec<u8>, Saved)> {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let (delivered, saved) =
        write_result_searching(bytes, false, spill, status, search, &mut out, &mut err)?;
    if !delivered {
        let message = String::from_utf8_lossy(&err);
        bail!("{}", message.strip_suffix('\n').unwrap_or(&message));
    }
    if status == RUN_TEXT {
        return Ok((out, saved));
    }
    out.truncate(out.strip_suffix(b"\n").map_or(out.len(), <[u8]>::len));
    Ok((out, saved))
}

fn answer<Call>(call: &mut Call, request: &[u8], spill: bool) -> Result<(Vec<u8>, Saved)>
where
    Call: FnMut(&[u8]) -> Result<(Vec<u8>, i32)>,
{
    let (result, json, saved) = render_with_search(call, request, None, spill)?;
    let mut line = Vec::with_capacity(result.len() + 32);
    line.extend_from_slice(br#"{"ok":true,"result":"#);
    if json {
        // In validated JSON, literal CR and LF can only be whitespace outside strings.
        line.extend(
            result
                .iter()
                .copied()
                .filter(|b| !matches!(b, b'\r' | b'\n')),
        );
    } else {
        serde_json::to_writer(&mut line, &String::from_utf8_lossy(&result))?;
    }
    line.push(b'}');
    Ok((line, saved))
}

fn failure(error: &anyhow::Error) -> Result<Vec<u8>> {
    let mut line = br#"{"ok":false,"error":"#.to_vec();
    serde_json::to_writer(&mut line, &format!("{error:#}"))?;
    line.push(b'}');
    Ok(line)
}

// Answer one JSON object per input line with one JSON line each, until EOF.
// With `spill` unset, large results stay in their response line.
pub(crate) fn run<Call>(
    mut call: Call,
    mut input: impl BufRead,
    mut output: impl Write,
    spill: bool,
) -> Result<()>
where
    Call: FnMut(&[u8]) -> Result<(Vec<u8>, i32)>,
{
    loop {
        let answered =
            match read_request(&mut input, MAX_TOOL_INPUT).context("reading a request")? {
                Request::Eof => return Ok(()),
                Request::TooLong => Err(anyhow::anyhow!("tool arguments exceed 8 MiB")),
                Request::Line(request) => answer(&mut call, &request, spill),
            };
        let (mut line, saved) = match answered {
            Ok(answered) => answered,
            Err(error) => (failure(&error)?, Saved::default()),
        };
        line.push(b'\n');
        output.write_all(&line).context("writing a response")?;
        output.flush().context("writing a response")?;
        saved.keep();
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Cursor};

    use super::*;
    use crate::protocol::{SPILL_BYTES, check_delivery, check_discard};
    use crate::{RUN_CONTENT, RUN_FAILED, RUN_SUCCEEDED};

    // The saved files stay, as they do once a response is delivered.
    fn render_kept<Call>(
        call: &mut Call,
        request: &[u8],
        search: Option<Search>,
    ) -> Result<(Vec<u8>, bool)>
    where
        Call: FnMut(&[u8]) -> Result<(Vec<u8>, i32)>,
    {
        let (out, json, saved) = render_with_search(call, request, search, true)?;
        saved.keep();
        Ok((out, json))
    }

    fn session(input: &[u8], call: impl FnMut(&[u8]) -> Result<(Vec<u8>, i32)>) -> Vec<String> {
        session_spilling(input, true, call)
    }

    fn session_spilling(
        input: &[u8],
        spill: bool,
        mut call: impl FnMut(&[u8]) -> Result<(Vec<u8>, i32)>,
    ) -> Vec<String> {
        let mut output = Vec::new();
        run(&mut call, Cursor::new(input), &mut output, spill).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.is_empty() || text.ends_with('\n'));
        text.lines().map(str::to_owned).collect()
    }

    fn echo(request: &[u8]) -> Result<(Vec<u8>, i32)> {
        Ok((request.to_vec(), RUN_SUCCEEDED))
    }

    #[test]
    fn each_line_gets_one_response_and_eof_ends_the_session() {
        let lines = session(b"{\"a\":1}\n{\"b\": [2, 3]}\n{\"c\":4}", echo);
        assert_eq!(
            lines,
            [
                r#"{"ok":true,"result":{"a":1}}"#,
                r#"{"ok":true,"result":{"b": [2, 3]}}"#,
                r#"{"ok":true,"result":{"c":4}}"#,
            ]
        );
        assert!(session(b"", echo).is_empty());
    }

    #[test]
    fn formatted_json_stays_in_one_response_frame() {
        let lines = session(b"{}\n", |_| {
            Ok((b"{\n  \"value\": 2\n}".to_vec(), RUN_SUCCEEDED))
        });
        assert_eq!(lines, [r#"{"ok":true,"result":{  "value": 2}}"#]);
    }

    #[test]
    fn a_bad_request_is_answered_and_the_next_one_runs() {
        let mut calls = 0;
        let lines = session(b"not json\n\n[1]\n-\n--fields\n{}\n", |request| {
            calls += 1;
            echo(request)
        });
        assert_eq!(calls, 1);
        let errors: Vec<Value> = lines[..5]
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        for error in &errors {
            assert_eq!(error["ok"], false);
            assert!(
                error["error"]
                    .as_str()
                    .unwrap()
                    .starts_with("expected a JSON object: "),
                "{error}"
            );
        }
        assert_eq!(lines[5], r#"{"ok":true,"result":{}}"#);
        assert_eq!(lines.len(), 6);
    }

    #[test]
    fn a_line_over_the_limit_is_answered_without_keeping_it() {
        let mut input = vec![b'x'; MAX_TOOL_INPUT + 1];
        input.extend_from_slice(b"\n{}\n");
        let mut calls = 0;
        let lines = session(&input, |request| {
            calls += 1;
            echo(request)
        });
        assert_eq!(calls, 1);
        assert_eq!(
            lines,
            [
                r#"{"ok":false,"error":"tool arguments exceed 8 MiB"}"#,
                r#"{"ok":true,"result":{}}"#
            ]
        );

        let mut exact = br#"{"k":""#.to_vec();
        exact.resize(MAX_TOOL_INPUT - 2, b'y');
        exact.extend_from_slice(b"\"}\n");
        assert_eq!(exact.len(), MAX_TOOL_INPUT + 1);
        let mut sent = 0;
        let lines = session(&exact, |request| {
            sent = request.len();
            echo(b"{}")
        });
        assert_eq!(lines, [r#"{"ok":true,"result":{}}"#]);
        assert_eq!(sent, MAX_TOOL_INPUT);
        assert_eq!(
            session(&exact[..exact.len() - 1], |_| bail!("stop")),
            [r#"{"ok":false,"error":"stop"}"#]
        );
        assert_eq!(
            session(&[&exact[..exact.len() - 1], b"z\n"].concat(), echo),
            [r#"{"ok":false,"error":"tool arguments exceed 8 MiB"}"#]
        );
    }

    #[test]
    fn failures_text_and_spilled_results_keep_their_meaning() {
        let lines = session(b"{}\n{}\n{}\n{}\n{}\n", {
            let mut turn = 0;
            move |_| {
                turn += 1;
                match turn {
                    1 => Ok((
                        br#"{"isError":true,"content":[{"type":"text","text":"no \"x\""}]}"#
                            .to_vec(),
                        RUN_FAILED,
                    )),
                    2 => Ok((
                        br#"{"isError":true,"content":[{"type":"image"}]}"#.to_vec(),
                        RUN_FAILED,
                    )),
                    3 => Ok((br#""line one\nline two""#.to_vec(), crate::RUN_TEXT)),
                    4 => Ok((br#"[{"type":"text","text":"a"}]"#.to_vec(), RUN_CONTENT)),
                    _ => bail!("mount changed"),
                }
            }
        });
        assert_eq!(
            lines,
            [
                r#"{"ok":false,"error":"no \"x\""}"#,
                r#"{"ok":false,"error":"{\"isError\":true,\"content\":[{\"type\":\"image\"}]}"}"#,
                r#"{"ok":true,"result":"line one\nline two"}"#,
                r#"{"ok":true,"result":[{"type":"text","text":"a"}]}"#,
                r#"{"ok":false,"error":"mount changed"}"#,
            ]
        );
    }

    #[test]
    fn a_large_result_is_saved_and_a_large_error_is_kept() {
        let big = format!(r#"{{"data":"{}"}}"#, "x".repeat(SPILL_BYTES));
        let lines = session(b"{}\n", |_| Ok((big.clone().into_bytes(), RUN_SUCCEEDED)));
        let response: Value = serde_json::from_str(&lines[0]).unwrap();
        let notice = response["result"].as_str().unwrap();
        check_delivery(notice, &format!("{big}\n"));

        let error = format!(
            r#"{{"isError":true,"error":"{}"}}"#,
            "e".repeat(3 * SPILL_BYTES)
        );
        let lines = session(b"{}\n", |_| Ok((error.clone().into_bytes(), RUN_FAILED)));
        let response: Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(response["error"].as_str().unwrap(), error);
    }

    #[test]
    fn a_search_keeps_the_saved_file_and_shows_only_matching_passages() {
        let terms = |text: &str| {
            Some(Search {
                terms: text.to_owned(),
                explicit: true,
            })
        };
        let mut text = String::new();
        for section in 0..400 {
            text.push_str(&format!(
                "# S{section}\nfiller words {section} padding padding for the spill threshold\n"
            ));
        }
        text.push_str("# Fault\nupstream timeout reached\n");
        let mut call = |_: &[u8]| Ok::<_, anyhow::Error>((serde_json::to_vec(&text)?, RUN_TEXT));
        let (found, json) = render_kept(&mut call, b"{}", terms("upstream timeout")).unwrap();
        assert!(!json);
        let found = String::from_utf8(found).unwrap();
        let passages = check_delivery(&found, &text);
        assert_eq!(
            passages,
            "Matching passages (line ranges refer to the file):\n\
             passages=401 matches=1 shown=1\n801-802:# Fault upstream timeout reached\n"
        );

        for search in [terms("kubernetes"), terms(" , "), None] {
            let (out, _) = render_kept(&mut call, b"{}", search).unwrap();
            let out = String::from_utf8(out).unwrap();
            assert!(
                out.contains(" bytes). Search first with oxmcp result-search"),
                "{out}"
            );
            assert!(out.contains("\nPreview\n# S0"), "{out}");
            check_delivery(&out, &text);
        }

        let mut small =
            |_: &[u8]| -> Result<_> { Ok((br#""short upstream timeout""#.to_vec(), RUN_TEXT)) };
        let (out, _) = render_kept(&mut small, b"{}", terms("upstream")).unwrap();
        assert_eq!(out, b"short upstream timeout");
        let mut failed = |_: &[u8]| -> Result<_> {
            Ok((
                br#"{"isError":true,"error":"upstream"}"#.to_vec(),
                RUN_FAILED,
            ))
        };
        let error = render_kept(&mut failed, b"{}", terms("upstream")).unwrap_err();
        assert_eq!(format!("{error}"), r#"{"isError":true,"error":"upstream"}"#);
    }

    #[test]
    fn a_saved_file_is_removed_when_its_response_is_not_delivered() {
        struct Failing<'a>(&'a mut Vec<u8>);
        impl Write for Failing<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.extend_from_slice(bytes);
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let big = format!(r#"{{"data":"{}"}}"#, "x".repeat(SPILL_BYTES));
        let mut attempted = Vec::new();
        let call = |_: &[u8]| Ok((big.clone().into_bytes(), RUN_SUCCEEDED));
        run(call, Cursor::new(b"{}\n"), Failing(&mut attempted), true).unwrap_err();
        let response: Value = serde_json::from_slice(&attempted).unwrap();
        let notice = response["result"].as_str().unwrap();
        check_discard(notice, big.len() + 1);
    }

    #[test]
    fn a_closed_output_ends_the_session() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let error = run(echo, Cursor::new(b"{}\n{}\n"), Closed, true).unwrap_err();
        assert_eq!(format!("{error}"), "writing a response");
    }

    #[test]
    fn disabled_spilling_keeps_large_results_inline_on_one_connection() {
        let text = "t".repeat(2 * SPILL_BYTES);
        let big = format!(r#"{{"data":"{}"}}"#, "x".repeat(SPILL_BYTES));
        let image = format!(
            r#"[{{"type":"image","data":"{}","mimeType":"image/png"}}]"#,
            "A".repeat(SPILL_BYTES)
        );
        let error = format!(
            r#"{{"isError":true,"error":"{}"}}"#,
            "e".repeat(3 * SPILL_BYTES)
        );
        let mut calls = 0;
        let lines = session_spilling(b"{}\n{}\n{}\n{}\n{}\n", false, |_| {
            calls += 1;
            match calls {
                1 => Ok((serde_json::to_vec(&text)?, RUN_TEXT)),
                2 => Ok((big.clone().into_bytes(), RUN_SUCCEEDED)),
                3 => Ok((image.clone().into_bytes(), RUN_CONTENT)),
                4 => Ok((error.clone().into_bytes(), RUN_FAILED)),
                _ => bail!("mount changed"),
            }
        });
        // One call per request, one line per call, and nothing replayed.
        assert_eq!(calls, 5);
        assert_eq!(lines.len(), 5);
        for line in &lines[..3] {
            assert!(!line.contains("result saved to"), "{line}");
        }
        let response = |index: usize| serde_json::from_str::<Value>(&lines[index]).unwrap();
        assert_eq!(response(0)["result"].as_str().unwrap(), text);
        assert_eq!(lines[1], format!(r#"{{"ok":true,"result":{big}}}"#));
        assert_eq!(lines[2], format!(r#"{{"ok":true,"result":{image}}}"#));
        assert_eq!(response(3)["error"].as_str().unwrap(), error);
        assert_eq!(lines[4], r#"{"ok":false,"error":"mount changed"}"#);

        // The default still saves the same results to files and keeps the JSON lines.
        let lines = session(b"{}\n", |_| Ok((big.clone().into_bytes(), RUN_SUCCEEDED)));
        let notice = serde_json::from_str::<Value>(&lines[0]).unwrap();
        check_delivery(notice["result"].as_str().unwrap(), &format!("{big}\n"));

        // Input limits and bad requests are unchanged without spilling.
        let lines = session_spilling(b"[1]\n", false, echo);
        assert!(lines[0].starts_with(r#"{"ok":false,"error":"expected a JSON object: "#));
        let mut input = vec![b'x'; MAX_TOOL_INPUT + 1];
        input.push(b'\n');
        assert_eq!(
            session_spilling(&input, false, echo),
            [r#"{"ok":false,"error":"tool arguments exceed 8 MiB"}"#]
        );
    }
}
