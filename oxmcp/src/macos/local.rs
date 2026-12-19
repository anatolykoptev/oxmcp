//! A native HTTP transport for OxMCP's supervised local tools.
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::ffi::OsString;
use std::net::Ipv4Addr;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HOST, ORIGIN};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use oxmcp_vfs::{LocalServer, SERVER_FLAG, local_token};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::system::{Signals, uid};
use super::validate_name;

type Reply = Response<Full<Bytes>>;
const BODY_LIMIT: usize = 4 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(120);
struct Service {
    host: String,
    token: zeroize::Zeroizing<String>,
    servers: BTreeMap<String, LocalServer>,
}

fn empty(status: StatusCode) -> Reply {
    let mut response = Response::new(Full::default());
    *response.status_mut() = status;
    response
}

fn reply(id: Value, result: std::result::Result<Value, Value>) -> Reply {
    let value = match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(error) => json!({"jsonrpc":"2.0","id":id,"error":error}),
    };
    let mut response = Response::new(Full::new(Bytes::from(value.to_string())));
    response.headers_mut().insert(
        CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("application/json"),
    );
    response
}

impl Service {
    async fn handle(&self, req: Request<Incoming>) -> Reply {
        let h = req.headers();
        if h.get(HOST).map(|v| v.as_bytes()) != Some(self.host.as_bytes()) || h.contains_key(ORIGIN)
        {
            return empty(StatusCode::FORBIDDEN);
        }
        let Some(bearer) = h
            .get(AUTHORIZATION)
            .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "))
        else {
            return empty(StatusCode::UNAUTHORIZED);
        };
        if h.get_all(AUTHORIZATION).iter().count() != 1
            || !bool::from(self.token.as_bytes().ct_eq(bearer))
        {
            return empty(StatusCode::UNAUTHORIZED);
        }
        let Some(server) = self.servers.get(req.uri().path()) else {
            return empty(StatusCode::NOT_FOUND);
        };
        if req.method() != Method::POST {
            let mut resp = empty(StatusCode::METHOD_NOT_ALLOWED);
            resp.headers_mut().insert(
                hyper::header::ALLOW,
                hyper::header::HeaderValue::from_static("POST"),
            );
            return resp;
        }
        if !h
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"))
            })
        {
            return empty(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        let Ok(body) = timeout(
            Duration::from_secs(10),
            Limited::new(req.into_body(), BODY_LIMIT).collect(),
        )
        .await
        else {
            return empty(StatusCode::REQUEST_TIMEOUT);
        };
        let Ok(body) = body else {
            return empty(StatusCode::PAYLOAD_TOO_LARGE);
        };
        let Ok(mut msg) = serde_json::from_slice::<Value>(&body.to_bytes()) else {
            return empty(StatusCode::BAD_REQUEST);
        };
        let Some(method) = msg["method"].as_str() else {
            return empty(StatusCode::BAD_REQUEST);
        };
        if msg["jsonrpc"] != "2.0" {
            return empty(StatusCode::BAD_REQUEST);
        }
        if msg.get("id").is_none() && method.starts_with("notifications/") {
            return empty(StatusCode::ACCEPTED);
        }
        if !(msg["id"].is_i64() || msg["id"].is_string()) {
            return empty(StatusCode::BAD_REQUEST);
        }
        let result = match timeout(DEADLINE, server.rpc(method, &msg["params"])).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => Err(
                json!({"code":-32603,"message":"Local MCP operation failed. Check the server before retrying."}),
            ),
            Err(_) => Err(
                json!({"code":-32603,"message":"Local MCP deadline reached. Delivery unknown."}),
            ),
        };
        reply(msg["id"].take(), result)
    }
}

pub(super) async fn run(args: &[OsString]) -> Result<()> {
    let [port, helper, dir, flag, seconds, rest @ ..] = args else {
        anyhow::bail!("expected PORT TOKEN_COMMAND CACHE_DIR --idle-timeout SECONDS and servers")
    };
    let mut rest = rest;
    let port = port.to_str().context("invalid port")?.parse::<u16>()?;
    ensure!(
        port > 0 && flag == "--idle-timeout" && Path::new(helper).is_absolute(),
        "expected port, absolute helper and --idle-timeout"
    );
    let idle = Duration::from_secs(seconds.to_str().context("invalid idle timeout")?.parse()?);
    let dir = Path::new(dir);
    let attr = dir.symlink_metadata()?;
    ensure!(
        dir.is_absolute() && attr.is_dir() && attr.uid() == uid() && attr.mode() & 0o777 == 0o700,
        "expected a private cache directory"
    );
    let token = local_token(helper.into()).await?;
    ensure!(!token.is_empty(), "empty listener credential");
    let mut servers = BTreeMap::new();
    while !rest.is_empty() {
        let [flag, name, cmd, args @ ..] = rest else {
            anyhow::bail!("missing command")
        };
        ensure!(
            flag == SERVER_FLAG && cmd == "--command",
            "expected {SERVER_FLAG} NAME --command PROGRAM"
        );
        let name = name.to_str().context("invalid server name")?;
        validate_name(name)?;
        let n = args
            .iter()
            .position(|v| v == SERVER_FLAG)
            .unwrap_or(args.len());
        let path = format!("/servers/{name}/mcp");
        ensure!(!servers.contains_key(&path), "duplicate server");
        servers.insert(path, LocalServer::new(name, &args[..n], idle, dir).await?);
        rest = &args[n..];
    }
    ensure!(!servers.is_empty(), "no servers");
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let mut signals = Signals::install()?;
    let service = Arc::new(Service {
        token,
        host: listener.local_addr()?.to_string(),
        servers,
    });
    let mut tasks = JoinSet::new();
    let stop = signals.wait();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => break,
            Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                if result.is_err() {
                    super::report(format_args!("a local connection task stopped unexpectedly"));
                }
            }
            accepted = listener.accept(), if tasks.len() < 64 => {
                let (socket, _) = accepted?;
                let service = service.clone();
                tasks.spawn(async move {
                    let handler = service_fn(move |req| {
                        let service = service.clone();
                        async move { Ok::<_, Infallible>(service.handle(req).await) }
                    });
                    // A peer may close its connection at any time. Never log its headers or body.
                    let _ = http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(15))
                        .serve_connection(TokioIo::new(socket), handler)
                        .await;
                });
            }
        }
    }
    tasks.shutdown().await;
    for server in service.servers.values() {
        server.shutdown().await?;
    }
    Ok(())
}
