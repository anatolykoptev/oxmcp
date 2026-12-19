//! A local, tools-only HTTP endpoint uses the same stdio leases and catalog store as a mount.
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rmcp::service::ServiceError;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{Connector, Deprecated, Live, Server, supervise};
use crate::catalog_budget::CatalogBudget;
use crate::supervisor::{Lease, Supervisor};
use crate::{catalog_cache, credential, mcp};

/// Obtain the listener credential once at startup, without passing it to children.
pub async fn local_token(program: PathBuf) -> Result<zeroize::Zeroizing<String>> {
    credential::TokenCommand::new(program, Arc::default())
        .token()
        .await
        .map(|token| zeroize::Zeroizing::new(token.to_string()))
}

struct Catalog {
    info: Value,
    tools: Value,
    verified: Weak<Live>,
}

/// A stateless tool catalog. The first call after idle checks the catalog on the new link.
pub struct LocalServer {
    supervisor: Arc<Supervisor<Live>>,
    dir: PathBuf,
    key: catalog_cache::Key,
    catalog: Mutex<Option<Catalog>>,
}

async fn tools(source: &mcp::Source) -> Result<Value> {
    let tools = mcp::list(
        source,
        "tools/list",
        "tools",
        None,
        &CatalogBudget::default(),
    )
    .await?;
    ensure!(!tools.is_empty(), "empty tool catalog");
    Ok(json!({"tools": tools}))
}

impl LocalServer {
    pub async fn new(name: &str, args: &[OsString], idle: Duration, dir: &Path) -> Result<Self> {
        ensure!(
            !idle.is_zero() && idle <= crate::MAX_IDLE_TIMEOUT,
            "invalid idle timeout"
        );
        ensure!(
            args.first().is_some_and(|p| Path::new(p).is_absolute()),
            "expected absolute command path"
        );
        let mut command = vec![OsString::from("--command")];
        command.extend_from_slice(args);
        let mut server = Server::parse(
            Some(name.to_owned()),
            OsStr::new("stdio://"),
            &command,
            &mut None,
            &mut None,
            &mut Deprecated::default(),
        )?;
        server.default_idle_timeout(Some(idle));
        let key = catalog_cache::key(
            &format!("local-stdio:{name}"),
            args,
            Some(&std::env::current_dir()?),
        );
        let mut catalog = None;
        if let Some(entry) = catalog_cache::load(dir, &key)
            && entry.credential.is_none()
            && let Some(info) = entry.recording.initialize()
            && let Ok(tools) = tools(&mcp::Source::replay(entry.recording)).await
        {
            catalog = Some(Catalog {
                info,
                tools,
                verified: Weak::new(),
            });
        }
        let connector = Arc::new(Connector {
            server,
            token_envs: Arc::default(),
            cache: None,
        });
        Ok(Self {
            supervisor: supervise(connector, Ok(None), None),
            dir: dir.to_owned(),
            key,
            catalog: Mutex::new(catalog),
        })
    }

    async fn refresh(&self, link: &Lease<Live>, previous: Option<&Catalog>) -> Result<Catalog> {
        let client = link.client();
        let info = client.peer_info().context("missing server info")?;
        let caps = &info.capabilities;
        ensure!(caps.tools.is_some(), "server has no tools");
        if caps.resources.is_some() {
            let r = client.list_resources(None).await?;
            let t = client.list_resource_templates(None).await?;
            ensure!(
                r.resources.is_empty()
                    && r.next_cursor.is_none()
                    && t.resource_templates.is_empty()
                    && t.next_cursor.is_none(),
                "nonempty resource catalog"
            );
        }
        if caps.prompts.is_some() {
            let p = client.list_prompts(None).await?;
            ensure!(
                p.prompts.is_empty() && p.next_cursor.is_none(),
                "nonempty prompt catalog"
            );
        }
        let info = serde_json::to_value(info)?;
        let source = mcp::Source::live(client.clone())?;
        let tools = tools(&source).await?;
        source.record("initialize", None, vec![info.clone()]);
        // A cold call normally finds the same metadata. Avoid a synchronous fsync on that path.
        if previous.is_none_or(|old| old.info != info || old.tools != tools) {
            catalog_cache::store(&self.dir, &self.key, None, &source.recording())?;
        }
        Ok(Catalog {
            info,
            tools,
            verified: link.weak_link(),
        })
    }

    async fn metadata(&self, initialize: bool) -> Result<Value> {
        let mut state = self.catalog.lock().await;
        if state.is_none() {
            let link = self.supervisor.lease().await?;
            *state = Some(self.refresh(&link, None).await?);
        }
        let catalog = state.as_ref().context("missing local catalog")?;
        Ok(if initialize {
            catalog.info.clone()
        } else {
            catalog.tools.clone()
        })
    }

    async fn call(&self, params: &Value) -> Result<std::result::Result<Value, Value>> {
        let name = params["name"].as_str().context("missing name")?;
        let args = match params.get("arguments") {
            None => serde_json::Map::new(),
            Some(Value::Object(v)) => v.clone(),
            _ => {
                return Ok(Err(
                    json!({"code":-32602,"message":"Expected object arguments"}),
                ));
            }
        };
        let link = self.supervisor.lease().await?;
        {
            let mut catalog = self.catalog.lock().await;
            if !catalog
                .as_ref()
                .is_some_and(|c| c.verified.ptr_eq(&link.weak_link()))
            {
                let fresh = self.refresh(&link, catalog.as_ref()).await?;
                let find = |c: &Catalog| {
                    c.tools["tools"]
                        .as_array()
                        .and_then(|ts| ts.iter().find(|t| t["name"] == name))
                        .cloned()
                };
                let changed = catalog
                    .as_ref()
                    .is_some_and(|old| find(old) != find(&fresh));
                *catalog = Some(fresh);
                if changed {
                    return Ok(Err(
                        json!({"code":-32602,"message":"Tool definition changed. Refresh tools/list."}),
                    ));
                }
            }
            if !catalog
                .as_ref()
                .and_then(|c| c.tools["tools"].as_array())
                .is_some_and(|ts| ts.iter().any(|t| t["name"] == name))
            {
                return Ok(Err(json!({"code":-32602,"message":"Unknown tool"})));
            }
        }
        match mcp::call_tool(link.client(), name, args, mcp::TIMEOUT, None, None).await {
            Ok(result) => Ok(Ok(serde_json::to_value(result)?)),
            Err(ServiceError::McpError(err)) => Ok(Err(serde_json::to_value(err)?)),
            Err(err) => Err(err.into()),
        }
    }

    /// Only static discovery and tool calls are exposed. Calls never retry.
    pub async fn rpc(
        &self,
        method: &str,
        params: &Value,
    ) -> Result<std::result::Result<Value, Value>> {
        Ok(Ok(match method {
            "initialize" => {
                let mut info = self.metadata(true).await?;
                // Only advertise operations the stateless listener actually provides.
                let mut caps = json!({"tools":{"listChanged":false}});
                if info["capabilities"].get("resources").is_some() {
                    caps["resources"] = json!({"subscribe":false,"listChanged":false});
                }
                if info["capabilities"].get("prompts").is_some() {
                    caps["prompts"] = json!({"listChanged":false});
                }
                info["capabilities"] = caps;
                if let Some(v @ ("2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25")) =
                    params["protocolVersion"].as_str()
                {
                    info["protocolVersion"] = json!(v);
                } else {
                    info["protocolVersion"] = json!("2025-11-25");
                }
                info
            }
            "tools/list" => self.metadata(false).await?,
            "tools/call" => return self.call(params).await,
            "ping" => json!({}),
            "resources/list" => json!({"resources":[]}),
            "resources/templates/list" => json!({"resourceTemplates":[]}),
            "prompts/list" => json!({"prompts":[]}),
            _ => return Ok(Err(json!({"code":-32601,"message":"Method not found"}))),
        }))
    }

    #[cfg(test)]
    pub(super) fn phase(&self) -> super::Phase {
        self.supervisor.snapshot().phase
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.supervisor.shutdown().await.map_err(anyhow::Error::msg)
    }
}
