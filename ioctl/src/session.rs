// Modified in OxMCP.
use std::io::{self, BufRead, Write};

use anyhow::{Context, Result, bail};
use oxmcp_vfs::MAX_TOOL_INPUT;
use serde_json::{Map, Value};

use crate::protocol::{RUN_TEXT, Search, write_result_searching};

pub(crate) enum Line {
    Eof,
    TooLong,
    Request(Vec<u8>),
}

// One request line, without its newline. A line over `limit` is skipped as it
// is read, so it never takes more memory than the limit.
pub(crate) fn read_line(input: &mut impl BufRead, limit: usize) -> io::Result<Line> {
    let mut line = Vec::new();
    let mut too_long = false;
    let mut started = false;
    loop {
        let buffer = input.fill_buf()?;
        if buffer.is_empty() {
            return Ok(match (started, too_long) {
                (false, _) => Line::Eof,
                (true, true) => Line::TooLong,
                (true, false) => Line::Request(line),
            });
        }
        started = true;
        let newline = buffer.iter().position(|&byte| byte == b'\n');
        let chunk = &buffer[..newline.unwrap_or(buffer.len())];
        if too_long || chunk.len() > limit - line.len() {
            too_long = true;
            line = Vec::new();
        } else {
            line.extend_from_slice(chunk);
        }
        let used = newline.map_or(buffer.len(), |index| index + 1);
        input.consume(used);
        if newline.is_some() {
            return Ok(if too_long {
                Line::TooLong
            } else {
                Line::Request(line)
            });
        }
    }
}

// The session accepts untrusted JSON lines. MCP requests already came from an object.
fn render_with_search<Call>(
    call: &mut Call,
    request: &[u8],
    search: Option<Search>,
) -> Result<(Vec<u8>, bool)>
where
    Call: FnMut(&[u8]) -> Result<(Vec<u8>, i32)>,
{
    serde_json::from_slice::<Map<String, Value>>(request).context("expected a JSON object")?;
    let (bytes, status) = call(request)?;
    let out = render_result(&bytes, status, search)?;
    let json = status != RUN_TEXT && serde_json::from_slice::<Value>(&out).is_ok();
    Ok((out, json))
}

pub(crate) fn render_result(bytes: &[u8], status: i32, search: Option<Search>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut err = Vec::new();
    if !write_result_searching(bytes, false, true, status, search, &mut out, &mut err)? {
        let message = String::from_utf8_lossy(&err);
        bail!("{}", message.strip_suffix('\n').unwrap_or(&message));
    }
    if status == RUN_TEXT {
        return Ok(out);
    }
    out.truncate(out.strip_suffix(b"\n").map_or(out.len(), <[u8]>::len));
    Ok(out)
}

fn answer<Call>(call: &mut Call, request: &[u8]) -> Result<Vec<u8>>
where
    Call: FnMut(&[u8]) -> Result<(Vec<u8>, i32)>,
{
    let (result, json) = render_with_search(call, request, None)?;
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
    Ok(line)
}

fn failure(error: &anyhow::Error) -> Result<Vec<u8>> {
    let mut line = br#"{"ok":false,"error":"#.to_vec();
    serde_json::to_writer(&mut line, &format!("{error:#}"))?;
    line.push(b'}');
    Ok(line)
}

// Answer one JSON object per input line with one JSON line each, until EOF.
pub(crate) fn run<Call>(
    mut call: Call,
    mut input: impl BufRead,
    mut output: impl Write,
) -> Result<()>
where
    Call: FnMut(&[u8]) -> Result<(Vec<u8>, i32)>,
{
    loop {
        let answered = match read_line(&mut input, MAX_TOOL_INPUT).context("reading a request")? {
            Line::Eof => return Ok(()),
            Line::TooLong => Err(anyhow::anyhow!("tool arguments exceed 8 MiB")),
            Line::Request(request) => answer(&mut call, &request),
        };
        let mut line = match answered {
            Ok(line) => line,
            Err(error) => failure(&error)?,
        };
        line.push(b'\n');
        output.write_all(&line).context("writing a response")?;
        output.flush().context("writing a response")?;
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::protocol::SPILL_BYTES;
    use crate::{RUN_CONTENT, RUN_FAILED, RUN_SUCCEEDED};

    fn session(input: &[u8], mut call: impl FnMut(&[u8]) -> Result<(Vec<u8>, i32)>) -> Vec<String> {
        let mut output = Vec::new();
        run(&mut call, Cursor::new(input), &mut output).unwrap();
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
        let (path, _) = notice
            .strip_prefix("result saved to ")
            .unwrap()
            .split_once(" (")
            .unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), format!("{big}\n"));
        std::fs::remove_file(path).unwrap();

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
        let (found, json) =
            render_with_search(&mut call, b"{}", terms("upstream timeout")).unwrap();
        assert!(!json);
        let found = String::from_utf8(found).unwrap();
        let (path, rest) = found
            .strip_prefix("result saved to ")
            .unwrap()
            .split_once(" (")
            .unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
        std::fs::remove_file(path).unwrap();
        let (size, passages) = rest.split_once(" bytes). ").unwrap();
        assert_eq!(size, text.len().to_string());
        assert_eq!(
            passages,
            "Matching passages (line ranges refer to the file):\n\
             passages=401 matches=1 shown=1\n801-802:# Fault upstream timeout reached\n"
        );

        for search in [terms("kubernetes"), terms(" , "), None] {
            let (out, _) = render_with_search(&mut call, b"{}", search).unwrap();
            let out = String::from_utf8(out).unwrap();
            assert!(
                out.contains(" bytes). Search first with oxmcp result-search"),
                "{out}"
            );
            assert!(out.contains("\nPreview\n# S0"), "{out}");
            let path = out.strip_prefix("result saved to ").unwrap();
            std::fs::remove_file(path.split_once(" (").unwrap().0).unwrap();
        }

        let mut small =
            |_: &[u8]| -> Result<_> { Ok((br#""short upstream timeout""#.to_vec(), RUN_TEXT)) };
        let (out, _) = render_with_search(&mut small, b"{}", terms("upstream")).unwrap();
        assert_eq!(out, b"short upstream timeout");
        let mut failed = |_: &[u8]| -> Result<_> {
            Ok((
                br#"{"isError":true,"error":"upstream"}"#.to_vec(),
                RUN_FAILED,
            ))
        };
        let error = render_with_search(&mut failed, b"{}", terms("upstream")).unwrap_err();
        assert_eq!(format!("{error}"), r#"{"isError":true,"error":"upstream"}"#);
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
        let error = run(echo, Cursor::new(b"{}\n{}\n"), Closed).unwrap_err();
        assert_eq!(format!("{error}"), "writing a response");
    }
}
