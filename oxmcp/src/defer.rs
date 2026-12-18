// Modified in OxMCP.
mod cleanup;

use anyhow::{Context, Result, bail, ensure};
use oxmcp_vfs::{SHUTDOWN_GRACE, matches_response_id};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::process::{ExitCode, Stdio};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

const USAGE: &str = "oxmcp defer SHA256 REMINDER -- PROGRAM [ARG ...]";
const GUIDE: &str = "oxmcp_guide";

pub fn run(args: &[OsString]) -> ExitCode {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        println!(
            "{USAGE}\nKeep REMINDER visible and serve reviewed instructions on demand via {GUIDE}."
        );
        return ExitCode::SUCCESS;
    }
    match start(args) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("oxmcp defer: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn start(args: &[OsString]) -> Result<ExitCode> {
    let [digest, reminder, separator, program, argv @ ..] = args else {
        bail!("{USAGE}");
    };
    let digest = digest.to_str().context(USAGE)?;
    let reminder = reminder.to_str().context(USAGE)?;
    ensure!(
        separator == "--" && !reminder.trim().is_empty() && oxmcp_vfs::is_sha256_hex(digest),
        "{USAGE}"
    );
    let mut command = Command::new(program);
    command
        .args(argv)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(relay(command, digest, reminder))
}

enum Discovery {
    Handshake { modern: bool, seq: u64 },
    Tools { first: bool },
}

#[derive(Default)]
struct Session {
    pending: HashMap<Value, Discovery>,
    guide: Option<Value>,
    sent: u64,
    // Newest handshake request that has a success reply. Older replies no longer apply.
    settled: u64,
}

impl Session {
    fn take(&mut self, id: &Value) -> Option<Discovery> {
        if let Some(discovery) = self.pending.remove(id) {
            return Some(discovery);
        }
        let key = self
            .pending
            .keys()
            .find(|key| matches_response_id(key, id))?
            .clone();
        self.pending.remove(&key)
    }

    fn request(&mut self, message: Value) -> Option<Value> {
        let method = message["method"].as_str()?;
        let params = &message["params"];
        if method == "notifications/cancelled" {
            self.pending.remove(&params["requestId"]);
            return None;
        }
        let id = message.get("id")?;
        let discovery = match method {
            "initialize" | "server/discover" => {
                self.sent += 1;
                Discovery::Handshake {
                    modern: method == "server/discover",
                    seq: self.sent,
                }
            }
            "tools/list" => Discovery::Tools {
                first: params["cursor"].is_null(),
            },
            "tools/call" if params["name"] == GUIDE => {
                let guide = self.guide.as_ref()?;
                if params
                    .get("arguments")
                    .is_some_and(|a| a.as_object().is_none_or(|o| !o.is_empty()))
                {
                    return Some(
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"Guide takes no arguments"}}),
                    );
                }
                return Some(json!({"jsonrpc":"2.0","id":id,"result":guide}));
            }
            _ => return None,
        };
        self.pending.insert(id.clone(), discovery);
        None
    }

    fn reply(&mut self, message: &mut Value, digest: &str, reminder: &str) -> Result<bool> {
        // A server request can share an id with an outstanding client request.
        if message.get("method").is_some() {
            return Ok(false);
        }
        let Some(discovery) = self.take(&message["id"]) else {
            return Ok(false);
        };
        let Some(result) = message.get_mut("result") else {
            return Ok(false);
        };
        match discovery {
            Discovery::Handshake { modern, seq } => {
                if seq < self.settled {
                    return Ok(false);
                }
                self.settled = seq;
                self.guide = None;
                let Some(text) = result["instructions"].as_str() else {
                    return Ok(false);
                };
                if !result["capabilities"]["tools"].is_object()
                    || text.is_empty()
                    || format!("{:x}", Sha256::digest(text)) != digest
                {
                    return Ok(false);
                }
                let mut result_body = json!({"content":[{"type":"text","text":text}]});
                if modern {
                    result_body["resultType"] = "complete".into();
                }
                self.guide = Some(result_body);
                result["instructions"] = format!("Read {GUIDE} first. {reminder}").into();
            }
            Discovery::Tools { first } => {
                if self.guide.is_none() {
                    return Ok(false);
                }
                let tools = result
                    .get_mut("tools")
                    .and_then(Value::as_array_mut)
                    .context("invalid tools/list reply")?;
                ensure!(
                    !tools.iter().any(|t| t["name"] == GUIDE),
                    "server uses reserved tool {GUIDE}"
                );
                if !first {
                    return Ok(false);
                }
                tools.push(json!({
                    "name":GUIDE,
                    "description":"Read the full server instructions before using its tools.",
                    "inputSchema":{"type":"object","properties":{},"additionalProperties":false},
                    "annotations":{"readOnlyHint":true,"openWorldHint":false}
                }));
            }
        }
        Ok(true)
    }
}

async fn relay(mut command: Command, digest: &str, reminder: &str) -> Result<ExitCode> {
    let mut child = command.spawn().context("starting stdio server")?;
    let mut input = child.stdin.take().context("server stdin")?;
    let mut replies = BufReader::new(child.stdout.take().context("server stdout")?).lines();
    // A blocking read on the terminal must not keep the runtime alive after the server exits.
    let (tx, mut client) = mpsc::channel(1);
    // EOF must reach the timer even while a write to the server is blocked.
    let (closed, eof) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        for line in io::stdin().lock().lines() {
            if tx.blocking_send(line).is_err() {
                break;
            }
        }
        let _ = closed.send(());
    })?;
    let session = RefCell::new(Session::default());
    let session_ref = &session;
    let requests = async move {
        while let Some(line) = client.recv().await {
            let mut line = line?;
            if let Ok(message) = serde_json::from_str(&line)
                && let Some(reply) = session_ref.borrow_mut().request(message)
            {
                writeln!(io::stdout().lock(), "{reply}")?;
                continue;
            }
            line.push('\n');
            // A full queue can prevent the reader from reaching EOF. Bound a
            // stalled pipe write, not the duration of a running tool or a
            // large transfer that continues to make progress.
            let mut rest = line.as_bytes();
            while !rest.is_empty() {
                let n = tokio::time::timeout(oxmcp_vfs::DEFAULT_REQUEST_TIMEOUT, input.write(rest))
                    .await
                    .context("stdio server stopped reading requests")??;
                ensure!(n != 0, "stdio server input closed");
                rest = &rest[n..];
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    let responses = async {
        while let Some(mut line) = replies.next_line().await? {
            if !session.borrow().pending.is_empty()
                && let Ok(mut message) = serde_json::from_str(&line)
                && session.borrow_mut().reply(&mut message, digest, reminder)?
            {
                line = message.to_string();
            }
            writeln!(io::stdout().lock(), "{line}")?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let relay = async {
        tokio::pin!(responses);
        tokio::select! {
            result = requests => { result?; responses.await?; }
            result = &mut responses => result?,
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::pin!(relay);
    // One deadline covers draining queued requests, replies and process exit.
    let drained = tokio::select! {
        _ = eof => false,
        result = &mut relay => {
            if let Err(error) = result {
                return Err(cleanup::relay_error(error, child.kill().await));
            }
            true
        }
    };
    let finish = async {
        if !drained && let Err(error) = relay.await {
            return Err(cleanup::relay_error(error, child.kill().await));
        }
        Ok::<_, anyhow::Error>(child.wait().await?)
    };
    let Ok(status) = tokio::time::timeout(SHUTDOWN_GRACE, finish).await else {
        child.kill().await?;
        return Ok(ExitCode::FAILURE);
    };
    Ok(status?
        .code()
        .and_then(|n| u8::try_from(n).ok())
        .map_or(ExitCode::FAILURE, ExitCode::from))
}
