// Modified in OxMCP.
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::sync::Arc;

use anyhow::{Context, Result};
use oxmcp_vfs::MAX_TOOL_INPUT;
use serde_json::{Map, Value, json};

use crate::protocol::{Request, Saved, Search, read_request, render_with_spill};

// The arguments are limited to MAX_TOOL_INPUT; the rest is the JSON-RPC envelope.
const LINE_LIMIT: usize = MAX_TOOL_INPUT + 64 * 1024;

const PARSE_ERROR: i32 = -32700;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;

struct Failure {
    code: i32,
    message: &'static str,
}

fn fail(code: i32, message: &'static str) -> Failure {
    Failure { code, message }
}

fn error_reply(id: &Value, failure: Failure) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":failure.code,"message":failure.message}})
}

fn initialize(params: &Value) -> Result<Value, Failure> {
    let version = oxmcp_vfs::mcp_version(&params["protocolVersion"])
        .ok_or(fail(INVALID_PARAMS, "protocolVersion must be a string"))?;
    Ok(json!({
        "protocolVersion": version,
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "oxmcp", "version": env!("CARGO_PKG_VERSION")},
    }))
}

/// What `tools/list` advertises about the served tool; a missing part gets a generic value.
#[derive(Default)]
pub(crate) struct Listing {
    pub(crate) read_only: bool,
    pub(crate) description: Option<String>,
    pub(crate) input_schema: Option<Value>,
    pub(crate) select: Option<String>,
}

const SEARCH: &str = "oxmcp_search";
const QUERY_CHARS: usize = 256;
const SEARCH_HINT: &str =
    "For targeted reads, set oxmcp_search to 2-4 local keywords on the first call.\n\n";
// Existing text arguments that already state what the caller looks for.
const TEXT_TERMS: [&str; 6] = ["query", "q", "question", "search", "keywords", "terms"];

// Fallback search text: the one existing text argument, only when exactly one is present.
fn argument_terms(arguments: &Map<String, Value>) -> Option<String> {
    let mut found = TEXT_TERMS
        .iter()
        .filter_map(|key| arguments.get(*key))
        .filter_map(Value::as_str)
        .filter(|text| !text.trim().is_empty());
    let text = found.next()?;
    found
        .next()
        .is_none()
        .then(|| text.chars().take(QUERY_CHARS).collect())
}

impl Listing {
    // Only extend plain, read-only object schemas. Never intercept a server field.
    fn local_search(&self) -> bool {
        let Some(schema) = &self.input_schema else {
            return false;
        };
        self.read_only
            && schema["properties"]
                .as_object()
                .is_some_and(|fields| !fields.contains_key(SEARCH))
            && !schema["required"]
                .as_array()
                .is_some_and(|names| names.iter().any(|key| key == SEARCH))
            && ![
                "$ref",
                "patternProperties",
                "propertyNames",
                "allOf",
                "anyOf",
                "oneOf",
                "if",
                "not",
                "dependencies",
                "dependentSchemas",
                "dependentRequired",
                "minProperties",
                "maxProperties",
                "const",
                "enum",
            ]
            .iter()
            .any(|key| schema.get(*key).is_some())
    }
}

fn definition(name: &str, listing: &Listing, grouped: bool) -> (String, Value) {
    let mut description = listing
        .description
        .clone()
        .unwrap_or_else(|| format!("Call the mounted MCP tool {name}."));
    let mut schema = listing
        .input_schema
        .clone()
        .unwrap_or_else(|| json!({"type":"object"}));
    if let Some(pointer) = &listing.select {
        description.insert_str(0, &format!("Returns only {pointer}. "));
    } else if listing.local_search() {
        if !grouped {
            description.insert_str(0, SEARCH_HINT);
        }
        schema["properties"][SEARCH] = json!({
            "type":"string", "maxLength":QUERY_CHARS,
            "description":"Omit for auto, empty string for plain preview."
        });
    }
    (description, schema)
}

fn tool_entry(name: &str, listing: &Listing) -> Value {
    let (description, schema) = definition(name, listing, false);
    let mut tool = json!({
        "name": name,
        "description": description,
        "inputSchema": schema,
    });
    if listing.read_only {
        tool["annotations"] = json!({"readOnlyHint": true});
    }
    tool
}

#[cfg(any(target_os = "macos", test))]
fn tool_list(name: &str, listing: &Listing) -> Value {
    json!({"tools": [tool_entry(name, listing)]})
}

// A rendered tool result. `structured` is set only for an inline selected field.
struct Outcome {
    text: String,
    is_error: bool,
    saved: Saved,
    structured: Option<Value>,
}

// The files the call saved are put in `saved`, to be kept once the reply is delivered.
// Only a tool named in `tools` is called.
fn tool_call(
    tools: &Value,
    call: &mut impl FnMut(&str, Map<String, Value>) -> Result<Outcome, Failure>,
    mut params: Value,
    saved: &mut Saved,
) -> Result<Value, Failure> {
    let unknown = || fail(INVALID_PARAMS, "unknown tool");
    let Some(Value::String(name)) = params.get_mut("name").map(Value::take) else {
        return Err(unknown());
    };
    let listed = tools["tools"]
        .as_array()
        .is_some_and(|list| list.iter().any(|tool| tool["name"] == name.as_str()));
    if !listed {
        return Err(unknown());
    }
    let arguments = match params["arguments"].take() {
        Value::Null => Map::new(),
        Value::Object(arguments) => arguments,
        _ => return Err(fail(INVALID_PARAMS, "arguments must be an object")),
    };
    let outcome = call(&name, arguments)?;
    *saved = outcome.saved;
    let mut result = json!({"content": [{"type": "text"}], "isError": outcome.is_error});
    result["content"][0]["text"] = Value::String(outcome.text);
    if let Some(structured) = outcome.structured {
        result["structuredContent"] = structured;
    }
    Ok(result)
}

fn prepare(
    listing: &Listing,
    mut arguments: Map<String, Value>,
) -> Result<(Vec<u8>, Option<Search>), Failure> {
    if let Some(required) = listing
        .input_schema
        .as_ref()
        .and_then(|s| s["required"].as_array())
        && required
            .iter()
            .filter_map(Value::as_str)
            .any(|key| !arguments.contains_key(key))
    {
        return Err(fail(
            INVALID_PARAMS,
            "missing required tool arguments, check tools/list",
        ));
    }
    let query = if listing.local_search() {
        match arguments.remove(SEARCH) {
            Some(_) if listing.select.is_some() => {
                return Err(fail(
                    INVALID_PARAMS,
                    "search unavailable for a selected field",
                ));
            }
            None if listing.select.is_some() => None,
            // No terms on an eligible read requests section excerpts.
            // An explicit empty field opts out of all local selection.
            None | Some(Value::Null) => Some(Search {
                terms: argument_terms(&arguments).unwrap_or_default(),
                explicit: false,
            }),
            Some(Value::String(text)) if text.is_empty() => None,
            Some(Value::String(text)) if text.chars().count() <= QUERY_CHARS => Some(Search {
                terms: text,
                explicit: true,
            }),
            _ => return Err(fail(INVALID_PARAMS, "invalid oxmcp_search")),
        }
    } else {
        None
    };
    Ok((
        serde_json::to_vec(&arguments).expect("a JSON value serializes"),
        query,
    ))
}

fn render(result: Result<(Vec<u8>, i32)>, query: Option<Search>, select: Option<&str>) -> Outcome {
    let output = result.and_then(|(bytes, status)| {
        if let Some(pointer) = select
            && status != crate::RUN_FAILED
        {
            anyhow::ensure!(
                bytes.len() <= crate::bm25::AUTO_LIMIT,
                "JSON result exceeds the local selection limit"
            );
            let decoded;
            let json = match status {
                crate::RUN_SUCCEEDED => bytes.as_slice(),
                crate::RUN_TEXT => {
                    decoded = serde_json::from_slice::<String>(&bytes)?;
                    decoded.as_bytes()
                }
                _ => anyhow::bail!("expected a JSON result for field selection"),
            };
            let estimate = crate::lookup::parse_allocation(json)
                .context("invalid JSON for field selection")?;
            anyhow::ensure!(
                estimate <= MAX_TOOL_INPUT,
                "JSON field selection exceeds the parse budget"
            );
            let mut value: Value =
                serde_json::from_slice(json).context("invalid JSON for field selection")?;
            let field = value
                .pointer_mut(pointer)
                .context("selected JSON field is missing")?;
            let selected = serde_json::to_vec(field)?;
            let (text, saved) = render_with_spill(&selected, crate::RUN_SUCCEEDED, None, true)?;
            let structured = saved
                .is_empty()
                .then(|| Value::Object(Map::from_iter([("value".into(), field.take())])));
            return Ok((text, saved, structured));
        }
        let (text, saved) = render_with_spill(&bytes, status, query, true)?;
        Ok((text, saved, None))
    });
    match output {
        Ok((text, saved, structured)) => {
            let text = String::from_utf8(text)
                .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
            Outcome {
                text,
                is_error: false,
                saved,
                structured,
            }
        }
        Err(error) => Outcome {
            text: format!("{error:#}"),
            is_error: true,
            saved: Saved::default(),
            structured: None,
        },
    }
}

// Each member uses the same validation and result rendering as a single mounted tool.
#[derive(Clone)]
pub struct Group<T> {
    tools: Arc<Value>,
    routed: bool,
    members: BTreeMap<String, (Arc<Listing>, T)>,
}

impl<T: Send> Group<T> {
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn new(name: &str, members: BTreeMap<String, (Listing, T)>) -> Result<Self> {
        let mut properties = Map::new();
        let mut search = false;
        for (key, (listing, _)) in &members {
            anyhow::ensure!(listing.read_only, "{key} is not declared read-only");
            let (description, mut schema) = definition(key, listing, true);
            search |= listing.select.is_none() && listing.local_search();
            anyhow::ensure!(
                listing.input_schema.is_some()
                    && schema["type"] == "object"
                    && !has_reference(&schema),
                "{key} needs a self-contained object schema"
            );
            schema["description"] = Value::String(description);
            properties.insert(key.clone(), schema);
        }
        let listing = Listing {
            read_only: true,
            select: None,
            description: Some(format!(
                "{}Read independent tools in one call. Supply arguments per tool ({{}} for none). Omit unused tools. Check each isError.",
                if search { SEARCH_HINT } else { "" }
            )),
            input_schema: Some(json!({
                "type": "object",
                "properties": properties,
                "minProperties": 1,
                "additionalProperties": false,
            })),
        };
        Ok(Self::with_tools(tool_list(name, &listing), false, members))
    }

    // List each member as its own tool instead of combining them.
    pub(crate) fn routed(members: BTreeMap<String, (Listing, T)>) -> Result<Self> {
        let mut tools = Vec::with_capacity(members.len());
        for (key, (listing, _)) in &members {
            anyhow::ensure!(listing.read_only, "{key} is not declared read-only");
            anyhow::ensure!(
                listing
                    .input_schema
                    .as_ref()
                    .is_some_and(|schema| schema["type"] == "object"),
                "{key} needs an object schema"
            );
            tools.push(tool_entry(key, listing));
        }
        Ok(Self::with_tools(json!({"tools": tools}), true, members))
    }

    fn with_tools(tools: Value, routed: bool, members: BTreeMap<String, (Listing, T)>) -> Self {
        Self {
            tools: Arc::new(tools),
            routed,
            members: members
                .into_iter()
                .map(|(key, (listing, tool))| (key, (Arc::new(listing), tool)))
                .collect(),
        }
    }

    /// The names of the member tools.
    #[cfg(any(target_os = "macos", test))]
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.members.keys().map(String::as_str)
    }

    /// Serve one independent MCP session, sharing only immutable tool descriptions.
    pub fn serve(
        &mut self,
        budget: Option<&crate::ByteBudget>,
        invoke: impl Fn(&mut T, &[u8]) -> Result<(Vec<u8>, i32)> + Sync,
        input: impl BufRead,
        output: impl Write,
    ) -> Result<()> {
        if self.routed {
            return route(
                &self.tools,
                &mut self.members,
                budget,
                invoke,
                input,
                output,
            );
        }
        serve_requests(
            &self.tools,
            budget,
            |_, args| {
                let (result, members) = match group_call(&mut self.members, &invoke, args) {
                    Ok((bytes, members)) => (Ok((bytes, crate::RUN_SUCCEEDED)), members),
                    Err(error) => (Err(error), Saved::default()),
                };
                let mut outcome = render(result, None, None);
                if !outcome.is_error {
                    outcome.saved.absorb(members);
                }
                Ok(outcome)
            },
            input,
            output,
        )
    }
}

fn group_call<T: Send>(
    members: &mut BTreeMap<String, (Arc<Listing>, T)>,
    invoke: &(impl Fn(&mut T, &[u8]) -> Result<(Vec<u8>, i32)> + Sync),
    mut args: Map<String, Value>,
) -> Result<(Vec<u8>, Saved)> {
    anyhow::ensure!(
        !args.is_empty() && args.keys().all(|key| members.contains_key(key)),
        "expected one or more listed tools"
    );
    let mut jobs = Vec::with_capacity(args.len());
    for (key, (listing, tool)) in members {
        let Some(value) = args.remove(key) else {
            continue;
        };
        let Value::Object(fields) = value else {
            anyhow::bail!("expected object arguments for {key}")
        };
        let (request, query) =
            prepare(listing, fields).map_err(|e| anyhow::anyhow!("{key}: {}", e.message))?;
        jobs.push((key, move || {
            let outcome = render(invoke(tool, &request), query, listing.select.as_deref());
            (
                json!({"text":outcome.text,"isError":outcome.is_error}),
                outcome.saved,
            )
        }));
    }
    let mut replies = Map::new();
    let mut saved = Saved::default();
    let (last, run_last) = jobs.pop().expect("a validated group has members");
    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::with_capacity(jobs.len());
        for (key, job) in jobs {
            handles.push((key, std::thread::Builder::new().spawn_scoped(scope, job)));
        }
        let (value, files) = run_last();
        saved.absorb(files);
        replies.insert(last.clone(), value);
        for (key, task) in handles {
            let value = match task {
                Ok(worker) => {
                    let (value, files) = worker
                        .join()
                        .map_err(|_| anyhow::anyhow!("worker failed for {key}"))?;
                    saved.absorb(files);
                    value
                }
                Err(e) => json!({"text":e.to_string(),"isError":true}),
            };
            replies.insert(key.clone(), value);
        }
        Ok(())
    })?;
    Ok((serde_json::to_vec(&replies)?, saved))
}

// Nesting a schema changes the document root for JSON pointers.
#[cfg(any(target_os = "macos", test))]
fn has_reference(value: &Value) -> bool {
    match value {
        Value::Object(o) => {
            o.contains_key("$ref") || o.contains_key("$dynamicRef") || o.values().any(has_reference)
        }
        Value::Array(a) => a.iter().any(has_reference),
        _ => false,
    }
}

// The reply to one request line, or none for a notification or a response.
// Files saved for the reply are put in `saved`.
fn answer<Call>(tools: &Value, call: &mut Call, line: Vec<u8>, saved: &mut Saved) -> Option<Value>
where
    Call: FnMut(&str, Map<String, Value>) -> Result<Outcome, Failure>,
{
    let Ok(mut message) = serde_json::from_slice::<Value>(&line) else {
        return Some(error_reply(
            &Value::Null,
            fail(PARSE_ERROR, "request is not JSON"),
        ));
    };
    // The parsed message owns what it needs; release the raw line before the tool runs.
    drop(line);
    let Some(message) = message.as_object_mut() else {
        return Some(error_reply(
            &Value::Null,
            fail(INVALID_REQUEST, "request is not an object"),
        ));
    };
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(error_reply(
            &Value::Null,
            fail(INVALID_REQUEST, "expected JSON-RPC 2.0"),
        ));
    }
    let method = message.remove("method")?;
    let id = message.remove("id");
    if id
        .as_ref()
        .is_some_and(|id| !id.is_string() && !id.is_number())
    {
        return Some(error_reply(
            &Value::Null,
            fail(INVALID_REQUEST, "id must be a string or a number"),
        ));
    }
    let Some(method) = method.as_str() else {
        return Some(error_reply(
            id.as_ref().unwrap_or(&Value::Null),
            fail(INVALID_REQUEST, "method must be a string"),
        ));
    };
    let id = id?;
    let params = message.remove("params").unwrap_or(Value::Null);
    let result = match method {
        "initialize" => initialize(&params),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools.clone()),
        "tools/call" => tool_call(tools, call, params, saved),
        _ => Err(fail(METHOD_NOT_FOUND, "method not found")),
    };
    Some(match result {
        Ok(result) => {
            let mut reply = json!({"jsonrpc":"2.0","id":id});
            reply["result"] = result;
            reply
        }
        Err(failure) => error_reply(&id, failure),
    })
}

// Serve the one tool `name` as an MCP server over newline-delimited JSON-RPC until EOF.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn run<Call>(
    name: &str,
    listing: &Listing,
    mut call: Call,
    input: impl BufRead,
    output: impl Write,
) -> Result<()>
where
    Call: FnMut(&[u8]) -> Result<(Vec<u8>, i32)>,
{
    serve_requests(
        &tool_list(name, listing),
        None,
        |_, arguments| {
            let (request, query) = prepare(listing, arguments)?;
            Ok(render(call(&request), query, listing.select.as_deref()))
        },
        input,
        output,
    )
}

// A call reaches only the member it names, once.
fn route<T>(
    tools: &Value,
    members: &mut BTreeMap<String, (Arc<Listing>, T)>,
    budget: Option<&crate::ByteBudget>,
    invoke: impl Fn(&mut T, &[u8]) -> Result<(Vec<u8>, i32)>,
    input: impl BufRead,
    output: impl Write,
) -> Result<()> {
    serve_requests(
        tools,
        budget,
        |name, arguments| {
            let (listing, tool) = members
                .get_mut(name)
                .expect("tool_call passes only listed names");
            let (request, query) = prepare(listing, arguments)?;
            let result = invoke(tool, &request);
            Ok(render(result, query, listing.select.as_deref()))
        },
        input,
        output,
    )
}

fn serve_requests(
    tools: &Value,
    budget: Option<&crate::ByteBudget>,
    mut call: impl FnMut(&str, Map<String, Value>) -> Result<Outcome, Failure>,
    mut input: impl BufRead,
    mut output: impl Write,
) -> Result<()> {
    loop {
        let mut saved = Saved::default();
        let reply = match read_request(&mut input, LINE_LIMIT).context("reading a request")? {
            Request::Eof => return Ok(()),
            Request::TooLong => Some(error_reply(
                &Value::Null,
                fail(INVALID_REQUEST, "request exceeds the size limit"),
            )),
            Request::Line(line) if line.trim_ascii().is_empty() => None,
            Request::Line(line) => {
                // A shared process parses the outer JSON envelope before member calls
                // acquire their own permits. Charge dense arrays before deserializing.
                let reservation = budget
                    .map(|pool| {
                        let estimate = crate::lookup::parse_allocation(&line)
                            .ok_or_else(|| fail(PARSE_ERROR, "request is not JSON"))?;
                        pool.reserve(line.capacity() + estimate).map_err(|_| {
                            fail(INVALID_REQUEST, "request exceeds the shared memory budget")
                        })
                    })
                    .transpose();
                match reservation {
                    Ok(_permit) => answer(tools, &mut call, line, &mut saved),
                    Err(error) => Some(error_reply(&Value::Null, error)),
                }
            }
        };
        let Some(reply) = reply else { continue };
        let text_len = reply["result"]["content"][0]["text"]
            .as_str()
            .map_or(0, str::len);
        let mut line = Vec::with_capacity(text_len + 256);
        serde_json::to_writer(&mut line, &reply)?;
        drop(reply);
        line.push(b'\n');
        output.write_all(&line).context("writing a response")?;
        output.flush().context("writing a response")?;
        saved.keep();
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::protocol::{SPILL_BYTES, check_delivery, check_discard};
    use crate::{RUN_FAILED, RUN_SUCCEEDED};

    fn serve(input: &[u8], call: impl FnMut(&[u8]) -> Result<(Vec<u8>, i32)>) -> Vec<Value> {
        let mut output = Vec::new();
        run(
            "lookup",
            &Listing::default(),
            call,
            Cursor::new(input),
            &mut output,
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.is_empty() || text.ends_with('\n'));
        text.lines().map(|line| line.parse().unwrap()).collect()
    }

    fn never(_: &[u8]) -> Result<(Vec<u8>, i32)> {
        panic!("the tool must not run")
    }

    fn call_request(arguments: &str) -> String {
        format!(
            r#"{{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{{"name":"lookup","arguments":{arguments}}}}}"#
        ) + "\n"
    }

    #[test]
    fn group_checks_all_members_before_dispatch_and_keeps_errors_separate() {
        let listing = |read_only| Listing {
            read_only,
            input_schema: Some(
                json!({"type":"object","properties":{"value":{"type":"integer"}},"required":["value"]}),
            ),
            description: None,
            select: None,
        };
        let members = |read_only| {
            std::collections::BTreeMap::from([
                ("left".to_string(), (listing(true), 1)),
                ("right".to_string(), (listing(read_only), 2)),
            ])
        };
        let invoke = |id: &mut i32, bytes: &[u8]| -> Result<_> {
            assert_eq!(
                serde_json::from_slice::<Value>(bytes)?,
                json!({"value":*id})
            );
            if *id == 2 {
                anyhow::bail!("not ready")
            }
            Ok((br#""first""#.to_vec(), crate::RUN_TEXT))
        };
        assert!(Group::new("lookup", members(false)).is_err());
        let dense = json!({"left":{"value":1, "ids":vec![1;4096]}});
        let input = call_request(r#"{"left":{"value":1},"right":{}}"#)
            + &call_request(r#"{"unknown":{}}"#)
            + &call_request(&dense.to_string())
            + &call_request(r#"{"left":{"value":1,"oxmcp_search":"first"},"right":{"value":2}}"#);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let mut output = Vec::new();
        Group::new("lookup", members(true))
            .unwrap()
            .serve(
                Some(&crate::ByteBudget::with_byte_limit(64 * 1024)),
                |id, bytes| {
                    calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    invoke(id, bytes)
                },
                Cursor::new(input),
                &mut output,
            )
            .unwrap();
        assert_eq!(calls.into_inner(), 2);
        let results: Vec<Value> = serde_json::Deserializer::from_slice(&output)
            .into_iter()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(results[0]["result"]["isError"] == true && results[1]["result"]["isError"] == true);
        assert_eq!(
            results[2]["error"]["message"],
            "request exceeds the shared memory budget"
        );
        let text = results[3]["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap(),
            json!({
                "left":{"text":"first","isError":false},
                "right":{"text":"not ready","isError":true}
            })
        );
    }

    #[test]
    fn group_selects_before_spilling_and_preserves_errors_and_nulls() {
        let mut members = std::collections::BTreeMap::new();
        for name in ["large", "missing", "failed", "text", "plain", "other"] {
            let listing = Listing {
                read_only: true,
                input_schema: Some(json!({"type":"object","properties":{}})),
                select: (!matches!(name, "plain" | "other")).then(|| "/a~1b/0".into()),
                ..Listing::default()
            };
            members.insert(name.to_string(), (listing, name));
        }
        let request = String::from("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n")
            + &call_request(r#"{"large":{},"missing":{},"failed":{},"text":{},"other":{}}"#)
            + &call_request(r#"{"plain":{}}"#);
        let caller = std::thread::current().id();
        let unselected = format!(r#"{{"data":"{}"}}"#, "x".repeat(SPILL_BYTES));
        let mut output = Vec::new();
        Group::new("lookup", members)
            .unwrap()
            .serve(
                None,
                |name, bytes| {
                    assert_eq!(bytes, b"{}");
                    Ok(match *name {
                        "large" => (
                            serde_json::to_vec(
                                &json!({"a/b":[false],"rest":"x".repeat(SPILL_BYTES)}),
                            )?,
                            RUN_SUCCEEDED,
                        ),
                        "missing" => (br#"{"hidden":42}"#.to_vec(), RUN_SUCCEEDED),
                        "failed" => (br#"{"error":"denied"}"#.to_vec(), RUN_FAILED),
                        "text" => (serde_json::to_vec(r#"{"a/b":[null]}"#)?, crate::RUN_TEXT),
                        "other" => (unselected.clone().into_bytes(), RUN_SUCCEEDED),
                        "plain" => {
                            assert_eq!(std::thread::current().id(), caller);
                            (b"{}".to_vec(), RUN_SUCCEEDED)
                        }
                        _ => panic!("unrequested member"),
                    })
                },
                Cursor::new(request),
                &mut output,
            )
            .unwrap();
        let replies = serde_json::Deserializer::from_slice(&output)
            .into_iter::<Value>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let tool = &replies[0]["result"]["tools"][0];
        assert_eq!(tool.to_string().matches(SEARCH_HINT.trim()).count(), 1);
        let props = &tool["inputSchema"]["properties"];
        assert!(props["large"]["properties"].get(SEARCH).is_none());
        assert_eq!(props["plain"]["properties"][SEARCH]["type"], "string");
        let text = replies[1]["result"]["content"][0]["text"].as_str().unwrap();
        let mut group: Value = serde_json::from_str(text).unwrap();
        let other = group.as_object_mut().unwrap().remove("other").unwrap();
        assert_eq!(other["isError"], false);
        let notice = other["text"].as_str().unwrap();
        check_delivery(notice, &format!("{unselected}\n"));
        assert_eq!(
            group,
            json!({
                "large":{"isError":false,"text":"false"},
                "text":{"isError":false,"text":"null"},
                "missing":{"isError":true,"text":"selected JSON field is missing"},
                "failed":{"isError":true,"text":r#"{"error":"denied"}"#}
            })
        );
        assert_eq!(
            replies[2]["result"]["content"][0]["text"],
            r#"{"plain":{"isError":false,"text":"{}"}}"#
        );
    }

    #[test]
    fn a_route_lists_each_native_tool_and_calls_only_the_named_one() {
        let listing = |field: &str| Listing {
            read_only: true,
            input_schema: Some(json!({"type":"object","properties":{field:{"type":"string"}}})),
            ..Listing::default()
        };
        let members = || {
            BTreeMap::from([
                ("alpha".to_string(), (listing("query"), "alpha")),
                ("beta".to_string(), (listing("url"), "beta")),
            ])
        };
        let call = |id: u32, name: &str, arguments: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{name}","arguments":{arguments}}}}}"#
            ) + "\n"
        };
        let large = format!("{}\n# Trace\ncoral lighthouse", "x".repeat(SPILL_BYTES));
        let input = String::from("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n")
            + &call(2, "gamma", "{}")
            + &call(3, "beta", r#"{"url":"u"}"#)
            + &call(
                4,
                "alpha",
                r#"{"query":"coral lighthouse","oxmcp_search":"coral lighthouse"}"#,
            );
        let calls = std::sync::Mutex::new(Vec::new());
        let mut output = Vec::new();
        let mut group = Group::routed(members()).unwrap();
        assert!(group.names().eq(["alpha", "beta"]));
        group
            .serve(
                None,
                |tool, bytes| {
                    let arguments = serde_json::from_slice::<Value>(bytes)?;
                    calls.lock().unwrap().push((*tool, arguments));
                    Ok(match *tool {
                        "beta" => (serde_json::to_vec("short")?, crate::RUN_TEXT),
                        _ => (serde_json::to_vec(&large)?, crate::RUN_TEXT),
                    })
                },
                Cursor::new(input),
                &mut output,
            )
            .unwrap();
        assert_eq!(
            calls.into_inner().unwrap(),
            [
                ("beta", json!({"url":"u"})),
                ("alpha", json!({"query":"coral lighthouse"})),
            ]
        );
        let replies = serde_json::Deserializer::from_slice(&output)
            .into_iter::<Value>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let tools = replies[0]["result"]["tools"].as_array().unwrap();
        let names: Vec<_> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["alpha", "beta"]);
        for (tool, field) in tools.iter().zip(["query", "url"]) {
            let properties = tool["inputSchema"]["properties"].as_object().unwrap();
            let mut keys: Vec<_> = properties.keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(keys, [SEARCH, field]);
            assert_eq!(tool["annotations"], json!({"readOnlyHint": true}));
            assert!(
                tool["description"]
                    .as_str()
                    .unwrap()
                    .starts_with(SEARCH_HINT)
            );
        }
        assert_eq!(replies[1]["error"]["code"], INVALID_PARAMS);
        assert_eq!(replies[1]["error"]["message"], "unknown tool");
        assert_eq!(replies[2]["result"]["content"][0]["text"], "short");
        let hit = replies[3]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(hit.contains("coral lighthouse") && hit.len() < large.len());
        check_delivery(hit, &large);

        let rejected = [
            Listing {
                read_only: false,
                ..listing("url")
            },
            Listing {
                input_schema: None,
                ..listing("url")
            },
            Listing {
                input_schema: Some(json!({"type":"array"})),
                ..listing("url")
            },
        ];
        for bad in rejected {
            let mut members = members();
            members.insert("beta".into(), (bad, "beta"));
            assert!(Group::routed(members).is_err());
        }
    }

    #[test]
    fn a_route_selects_a_field_and_checks_the_shared_budget_before_calling() {
        let listing = |select: Option<&str>| Listing {
            read_only: true,
            input_schema: Some(json!({"type":"object","properties":{}})),
            select: select.map(str::to_owned),
            ..Listing::default()
        };
        let members = BTreeMap::from([
            ("broken".to_string(), (listing(None), "broken")),
            ("state".to_string(), (listing(Some("/a~1b/0")), "state")),
        ]);
        let request = |name: &str, args: &str| call_request(args).replace("lookup", name);
        let dense = json!({"ids":vec![1;4096]}).to_string();
        let input = String::from("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n")
            + &request("state", &dense)
            + &request("state", r#"{"oxmcp_search":"first"}"#)
            + &request("state", "{}")
            + &request("broken", "{}");
        let calls = std::sync::Mutex::new(Vec::new());
        let mut output = Vec::new();
        Group::routed(members)
            .unwrap()
            .serve(
                Some(&crate::ByteBudget::with_byte_limit(64 * 1024)),
                |tool, bytes| {
                    assert_eq!(bytes, b"{}");
                    calls.lock().unwrap().push(*tool);
                    anyhow::ensure!(*tool == "state", "not ready");
                    let value = json!({"a/b":[false],"rest":"x".repeat(SPILL_BYTES)});
                    Ok((serde_json::to_vec(&value)?, RUN_SUCCEEDED))
                },
                Cursor::new(input),
                &mut output,
            )
            .unwrap();
        assert_eq!(calls.into_inner().unwrap(), ["state", "broken"]);
        let replies = serde_json::Deserializer::from_slice(&output)
            .into_iter::<Value>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let state = &replies[0]["result"]["tools"][1];
        assert_eq!(
            state["description"],
            "Returns only /a~1b/0. Call the mounted MCP tool state."
        );
        assert_eq!(
            state["inputSchema"],
            json!({"type":"object","properties":{}})
        );
        assert_eq!(
            replies[1]["error"]["message"],
            "request exceeds the shared memory budget"
        );
        assert_eq!(
            replies[2]["error"]["message"],
            "search unavailable for a selected field"
        );
        assert_eq!(
            replies[3]["result"]["structuredContent"],
            json!({"value":false})
        );
        assert_eq!(replies[3]["result"]["content"][0]["text"], "false");
        assert_eq!(replies[3]["result"]["isError"], false);
        assert_eq!(replies[4]["result"]["content"][0]["text"], "not ready");
        assert_eq!(replies[4]["result"]["isError"], true);
    }

    #[test]
    fn a_large_document_keeps_complete_decoded_lines_and_the_original_file() {
        let text = format!(
            "intro\r\n# Café\n\n\t\"quoted\"  \n{}\n{}",
            "x".repeat(200),
            "y".repeat(SPILL_BYTES)
        );
        let upstream = json!({"content": text});
        let listing = Listing {
            read_only: true,
            input_schema: Some(json!({"type":"object","properties":{}})),
            ..Listing::default()
        };
        let mut output = Vec::new();
        run(
            "lookup",
            &listing,
            |_| Ok((serde_json::to_vec(&upstream)?, RUN_SUCCEEDED)),
            Cursor::new(call_request("{}")),
            &mut output,
        )
        .unwrap();
        let reply: Value = serde_json::from_slice(&output).unwrap();
        let preview = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(preview.contains("0: \"intro\"\n1: \"# Café\"\n2: \"\"\n"));
        assert!(preview.contains(r#"3: "\t\"quoted\"  ""#));
        assert!(!preview.contains("4: "));
        check_delivery(preview, &format!("{upstream}\n"));
    }

    #[test]
    fn selection_rejects_dense_arrays_before_allocating_the_tree() {
        let bytes = format!(r#"{{"ok":true,"rows":[{}0]}}"#, "0,".repeat(200_000)).into_bytes();
        let outcome = render(Ok((bytes, RUN_SUCCEEDED)), None, Some("/ok"));
        assert_eq!(
            (outcome.text.as_str(), outcome.is_error),
            ("JSON field selection exceeds the parse budget", true)
        );
    }

    #[test]
    fn only_an_inline_selected_field_is_also_returned_as_structured_content() {
        let big = "x".repeat(SPILL_BYTES);
        let mut results = vec![
            (br#"{"v":null}"#.to_vec(), RUN_SUCCEEDED),
            (br#"{"v":{"k":[1,"x"]}}"#.to_vec(), RUN_SUCCEEDED),
            (
                serde_json::to_vec(&json!({"v":big})).unwrap(),
                RUN_SUCCEEDED,
            ),
            (br#"{"w":1}"#.to_vec(), RUN_SUCCEEDED),
            (br#"{"v":1}"#.to_vec(), RUN_FAILED),
        ]
        .into_iter();
        let listing = Listing {
            select: Some("/v".into()),
            ..Listing::default()
        };
        let mut output = Vec::new();
        run(
            "lookup",
            &listing,
            |_| Ok(results.next().unwrap()),
            Cursor::new(call_request("{}").repeat(5)),
            &mut output,
        )
        .unwrap();
        let replies = serde_json::Deserializer::from_slice(&output)
            .into_iter::<Value>()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let result = |index: usize| &replies[index]["result"];
        assert_eq!(result(0)["structuredContent"], json!({"value":null}));
        assert_eq!(result(0)["content"][0]["text"], "null");
        assert_eq!(
            result(1)["structuredContent"],
            json!({"value":{"k":[1,"x"]}})
        );
        assert_eq!(result(1)["content"][0]["text"], r#"{"k":[1,"x"]}"#);
        let notice = result(2)["content"][0]["text"].as_str().unwrap();
        check_delivery(
            notice,
            &format!("{}\n", serde_json::to_string(&big).unwrap()),
        );
        assert_eq!(result(3)["isError"], true);
        assert_eq!(result(4)["isError"], true);
        for index in 2..5 {
            assert!(result(index).get("structuredContent").is_none());
        }
    }

    #[test]
    fn a_saved_file_is_removed_when_its_reply_is_not_delivered() {
        struct Failing<'a>(&'a mut Vec<u8>);
        impl Write for Failing<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.extend_from_slice(bytes);
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let big = format!(r#"{{"data":"{}"}}"#, "x".repeat(SPILL_BYTES));
        let mut attempted = Vec::new();
        run(
            "lookup",
            &Listing::default(),
            |_| Ok((big.clone().into_bytes(), RUN_SUCCEEDED)),
            Cursor::new(call_request("{}")),
            Failing(&mut attempted),
        )
        .unwrap_err();
        let reply: Value = serde_json::from_slice(&attempted).unwrap();
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        check_discard(text, big.len() + 1);
    }

    #[test]
    fn the_handshake_picks_a_version_the_server_speaks() {
        let initialize = |version: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":"a","method":"initialize","params":{{"protocolVersion":"{version}","capabilities":{{}},"clientInfo":{{"name":"c","version":"1"}}}}}}"#
            ) + "\n"
        };
        let input = [
            initialize("2025-03-26"),
            initialize("2026-07-28"),
            initialize("2025-06-18"),
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_owned() + "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#.to_owned() + "\n",
        ]
        .concat();
        let replies = serve(input.as_bytes(), never);
        let versions: Vec<_> = replies[..3]
            .iter()
            .map(|reply| reply["result"]["protocolVersion"].as_str().unwrap())
            .collect();
        assert_eq!(versions, ["2025-03-26", "2025-11-25", "2025-06-18"]);
        assert_eq!(replies[0]["id"], "a");
        assert_eq!(replies[0]["result"]["capabilities"], json!({"tools": {}}));
        assert_eq!(replies[0]["result"]["serverInfo"]["name"], "oxmcp");
        assert_eq!(
            replies[3],
            json!({"jsonrpc":"2.0","id":2,"result":{}}),
            "the notification gets no reply, the ping does"
        );
        assert_eq!(replies.len(), 4);
    }

    #[test]
    fn only_the_configured_hint_is_advertised() {
        let request =
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"readOnlyHint":true}}"#;
        for filtered in [false, true] {
            let mut output = Vec::new();
            let listing = Listing {
                read_only: filtered,
                ..Listing::default()
            };
            run("lookup", &listing, never, Cursor::new(request), &mut output).unwrap();
            let reply: Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(
                reply["result"]["tools"][0]["annotations"]["readOnlyHint"].as_bool(),
                filtered.then_some(true)
            );
        }
        let bad = call_request("{}").replace("2.0", "1.0");
        assert_eq!(
            serve(bad.as_bytes(), never)[0]["error"]["code"],
            INVALID_REQUEST
        );
    }

    #[test]
    fn one_object_tool_is_listed_without_hints() {
        let replies = serve(
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}
{"jsonrpc":"2.0","id":2,"method":"server/discover"}
"#,
            never,
        );
        assert_eq!(
            replies[0]["result"],
            json!({"tools":[{
                "name":"lookup",
                "description":"Call the mounted MCP tool lookup.",
                "inputSchema":{"type":"object"},
            }]})
        );
        assert_eq!(replies[1]["error"]["code"], METHOD_NOT_FOUND);
        assert_eq!(replies[1]["id"], 2);
    }

    #[test]
    fn the_local_hint_precedes_the_original_description_and_preserves_server_fields() {
        let schema = json!({
            "type": "object",
            "required": ["url"],
            "properties": {
                "url": {"type": "string", "description": "Page to open."},
                "options": {
                    "type": "object",
                    "required": ["depth"],
                    "properties": {"depth": {"type": "integer", "minimum": 1}},
                },
            },
            "additionalProperties": false,
        });
        let listing = Listing {
            read_only: true,
            description: Some("Open a page.\nReturn its text.".into()),
            input_schema: Some(schema.clone()),
            select: None,
        };
        let mut output = Vec::new();
        let request = br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        run("lookup", &listing, never, Cursor::new(request), &mut output).unwrap();
        let mut reply: Value = serde_json::from_slice(&output).unwrap();
        let fields = reply["result"]["tools"][0]["inputSchema"]["properties"]
            .as_object_mut()
            .unwrap();
        let search = fields.remove(SEARCH).unwrap();
        assert_eq!(search["type"], "string");
        assert!(
            search["description"]
                .as_str()
                .unwrap()
                .contains("empty string")
        );
        assert_eq!(
            reply["result"],
            json!({"tools":[{
                "name":"lookup",
                "description":format!("{SEARCH_HINT}Open a page.\nReturn its text."),
                "inputSchema":schema,
                "annotations":{"readOnlyHint":true},
            }]})
        );
    }

    #[test]
    fn local_terms_never_reach_the_mount_and_server_parameters_keep_their_meaning() {
        let mut listing = Listing {
            read_only: true,
            input_schema: Some(
                json!({"type":"object","required":["url"],"properties":{"url":{"type":"string"}}}),
            ),
            ..Listing::default()
        };
        let args = json!({"url":"sample", "oxmcp_search":"ochre kestrel"});
        let request = call_request(&args.to_string());
        let mut output = Vec::new();
        let text = format!(
            "{}\n\n# Migration\nThe ochre kestrel arrived.\n",
            "filler\n".repeat(SPILL_BYTES / 4)
        );
        run(
            "lookup",
            &listing,
            |bytes| {
                assert_eq!(
                    serde_json::from_slice::<Value>(bytes).unwrap(),
                    json!({"url":"sample"})
                );
                Ok((serde_json::to_vec(&text)?, crate::RUN_TEXT))
            },
            Cursor::new(&request),
            &mut output,
        )
        .unwrap();
        let reply: Value = serde_json::from_slice(&output).unwrap();
        let hit = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(hit.contains("The ochre kestrel arrived."));
        assert!(hit.len() < SPILL_BYTES);
        check_delivery(hit, &text);

        let bad = call_request(r#"{"url":"ok","oxmcp_search":17}"#);
        let missing = call_request("{}");
        run("lookup", &listing, never, Cursor::new(missing), Vec::new()).unwrap();
        output.clear();
        run("lookup", &listing, never, Cursor::new(bad), &mut output).unwrap();
        let reply: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(reply["error"]["code"], INVALID_PARAMS);

        listing.input_schema.as_mut().unwrap()["properties"][SEARCH] = json!({"type":"string"});
        assert!(!listing.local_search());
        run(
            "lookup",
            &listing,
            |bytes| {
                assert_eq!(serde_json::from_slice::<Value>(bytes).unwrap(), args);
                Ok((br#""ok""#.to_vec(), crate::RUN_TEXT))
            },
            Cursor::new(request),
            Vec::new(),
        )
        .unwrap();
    }

    #[test]
    fn url_only_reads_show_source_lines_unless_the_caller_opts_out() {
        let listing = Listing {
            read_only: true,
            input_schema: Some(json!({"type":"object","properties":{"url":{"type":"string"}}})),
            ..Listing::default()
        };
        let text = format!(
            "# Intro\n{}\n```py\n# Example\nignore the example setting `blue`\n```\n## Limits\nSet `colour` to `green` before starting.\n",
            "x".repeat(SPILL_BYTES)
        );
        for (arguments, sections) in [
            (r#"{"url":"u"}"#, true),
            (r#"{"url":"u","oxmcp_search":""}"#, false),
        ] {
            let mut output = Vec::new();
            run(
                "lookup",
                &listing,
                |input| {
                    assert_eq!(input, br#"{"url":"u"}"#);
                    Ok((serde_json::to_vec(&text)?, crate::RUN_TEXT))
                },
                Cursor::new(call_request(arguments)),
                &mut output,
            )
            .unwrap();
            let reply: Value = serde_json::from_slice(&output).unwrap();
            let notice = reply["result"]["content"][0]["text"].as_str().unwrap();
            check_delivery(notice, &text);
            assert_eq!(notice.contains("8: Set `colour` to `green`"), sections);
            assert!(!notice.contains("blue"));
            assert_eq!(notice.contains("\nPreview\n"), !sections);
        }
    }

    #[test]
    fn only_an_explicit_hit_shortens_medium_text_and_preserves_the_original() {
        let listing = Listing {
            read_only: true,
            input_schema: Some(json!({"type":"object","properties":{"query":{"type":"string"}}})),
            ..Listing::default()
        };
        let text = format!(
            "# Setup\n{}\n# Example\n```rust\nlet coral = lighthouse();\n```\n",
            "unrelated line\n".repeat(400)
        );
        assert!(text.len() < SPILL_BYTES);
        for terms in [None, Some(""), Some("unknown"), Some("coral lighthouse")] {
            let mut args = json!({"query":"coral lighthouse"});
            if let Some(value) = terms {
                args[SEARCH] = json!(value);
            }
            let mut output = Vec::new();
            run(
                "lookup",
                &listing,
                |input| {
                    assert_eq!(input, br#"{"query":"coral lighthouse"}"#);
                    Ok((serde_json::to_vec(&text)?, crate::RUN_TEXT))
                },
                Cursor::new(call_request(&args.to_string())),
                &mut output,
            )
            .unwrap();
            let reply: Value = serde_json::from_slice(&output).unwrap();
            let result = reply["result"]["content"][0]["text"].as_str().unwrap();
            if terms != Some("coral lighthouse") {
                assert_eq!(result, text);
                continue;
            }
            assert!(result.len() < text.len() / 2);
            assert!(result.contains("let coral = lighthouse();"));
            check_delivery(result, &text);
        }
    }

    #[test]
    fn a_query_argument_selects_passages_in_the_original_response() {
        let listing = Listing {
            read_only: true,
            input_schema: Some(json!({"type":"object","properties":{"query":{"type":"string"}}})),
            ..Listing::default()
        };
        let text = format!("{}\n# Trace\ncoral lighthouse", "x".repeat(SPILL_BYTES));
        let request = call_request(r#"{"query":"coral lighthouse"}"#);
        let mut output = Vec::new();
        run(
            "lookup",
            &listing,
            |input| {
                assert_eq!(input, br#"{"query":"coral lighthouse"}"#);
                Ok((serde_json::to_vec(&text)?, crate::RUN_TEXT))
            },
            Cursor::new(request),
            &mut output,
        )
        .unwrap();
        let reply: Value = serde_json::from_slice(&output).unwrap();
        let hit = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(hit.contains("coral lighthouse"));
        check_delivery(hit, &text);
    }

    #[test]
    fn one_existing_text_argument_is_the_fallback_search() {
        let object = |value: Value| value.as_object().unwrap().clone();
        assert_eq!(
            argument_terms(&object(json!({"url":"u","query":"ochre kestrel"}))).as_deref(),
            Some("ochre kestrel")
        );
        assert_eq!(argument_terms(&object(json!({"url":"u"}))), None);
        assert_eq!(argument_terms(&object(json!({"q":"a","query":"b"}))), None);
        assert_eq!(argument_terms(&object(json!({"query":" "}))), None);
        let long = "x".repeat(QUERY_CHARS + 9);
        assert_eq!(
            argument_terms(&object(json!({"query":long})))
                .unwrap()
                .len(),
            QUERY_CHARS
        );
    }

    #[test]
    fn a_call_passes_its_arguments_and_reports_the_tool_result() {
        let mut seen = Vec::new();
        let mut turn = 0;
        let input = [
            call_request(r#"{"q":"a\nb","n":[1,2]}"#),
            call_request("null"),
            call_request("{}"),
        ]
        .concat();
        let replies = serve(input.as_bytes(), |request| {
            seen.push(String::from_utf8(request.to_vec()).unwrap());
            turn += 1;
            match turn {
                1 => Ok((br#"{"hits":[1]}"#.to_vec(), RUN_SUCCEEDED)),
                2 => Ok((
                    br#"{"isError":true,"content":[{"type":"text","text":"no such key"}]}"#
                        .to_vec(),
                    RUN_FAILED,
                )),
                _ => anyhow::bail!("tool mount changed"),
            }
        });
        let seen: Vec<Value> = seen.iter().map(|s| s.parse().unwrap()).collect();
        assert_eq!(
            seen,
            [json!({"q": "a\nb", "n": [1, 2]}), json!({}), json!({})]
        );
        let outcomes: Vec<_> = replies
            .iter()
            .map(|reply| {
                assert_eq!(reply["id"], 7);
                (
                    reply["result"]["content"][0]["text"].as_str().unwrap(),
                    reply["result"]["isError"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            outcomes,
            [
                (r#"{"hits":[1]}"#, false),
                ("no such key", true),
                ("tool mount changed", true),
            ]
        );
    }

    #[test]
    fn a_large_result_is_saved_as_a_file() {
        let big = format!(r#"{{"data":"{}"}}"#, "x".repeat(SPILL_BYTES));
        let replies = serve(call_request("{}").as_bytes(), |_| {
            Ok((big.clone().into_bytes(), RUN_SUCCEEDED))
        });
        let text = replies[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("oxmcp result-search -- FILE TERM..."));
        check_delivery(text, &format!("{big}\n"));
    }

    #[test]
    fn a_wrong_tool_or_arguments_never_reach_the_tool() {
        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"other","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"lookup","arguments":[1]}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call"}"#,
        ]
        .join("\n")
            + "\n";
        let replies = serve(input.as_bytes(), never);
        let codes: Vec<_> = replies
            .iter()
            .map(|reply| {
                (
                    reply["id"].as_i64().unwrap(),
                    reply["error"]["code"].as_i64(),
                )
            })
            .collect();
        assert_eq!(
            codes,
            [
                (1, Some(-32602)),
                (2, Some(-32602)),
                (3, Some(-32602)),
                (4, Some(-32602)),
            ]
        );
    }

    #[test]
    fn bad_input_is_answered_and_the_next_request_is_served() {
        let mut input = b"not json\n[1]\n   \n{\"jsonrpc\":\"2.0\",\"id\":[1],\"method\":\"ping\"}\n{\"jsonrpc\":\"2.0\",\"id\":9,\"result\":{}}\n".to_vec();
        input.extend(vec![b'x'; LINE_LIMIT + 1]);
        input.extend_from_slice(b"\n{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"ping\"}");
        let replies = serve(&input, never);
        let codes: Vec<_> = replies
            .iter()
            .map(|reply| reply["error"]["code"].as_i64())
            .collect();
        assert_eq!(
            codes,
            [Some(-32700), Some(-32600), Some(-32600), Some(-32600), None]
        );
        assert!(replies[..4].iter().all(|reply| reply["id"].is_null()));
        assert_eq!(replies[4], json!({"jsonrpc":"2.0","id":5,"result":{}}));
        assert_eq!(replies.len(), 5);
    }

    #[test]
    fn a_closed_output_ends_the_server() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let input = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let error = run(
            "lookup",
            &Listing::default(),
            never,
            Cursor::new(input),
            Closed,
        )
        .unwrap_err();
        assert_eq!(format!("{error}"), "writing a response");
    }
}
