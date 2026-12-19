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
    // Keep the last offered definitions until tools/list publishes the replacement.
    published: Option<Value>,
    // A live probe is not publication. Only tools/list commits this recording.
    pending: Option<Arc<mcp::Recording>>,
    verified: Weak<Live>,
}

/// A stateless tool catalog. The first call after idle checks the catalog on the new link.
pub struct LocalServer {
    supervisor: Arc<Supervisor<Live>>,
    dir: PathBuf,
    key: catalog_cache::Key,
    catalog: Mutex<Option<Catalog>>,
    publishing: Arc<Mutex<()>>,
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

fn definition<'a>(catalog: &'a Value, name: &str) -> Option<&'a Value> {
    catalog["tools"]
        .as_array()?
        .iter()
        .find(|tool| tool["name"] == name)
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
                published: None,
                pending: None,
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
            publishing: Arc::default(),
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
        let pending = previous
            .is_none_or(|old| old.pending.is_some() || old.info != info || old.tools != tools)
            .then(|| Arc::new(source.recording()));
        Ok(Catalog {
            info,
            tools,
            published: None,
            pending,
            verified: link.weak_link(),
        })
    }

    async fn metadata(&self, initialize: bool) -> Result<Value> {
        let mut state = self.catalog.lock().await;
        if state.is_none() {
            let link = self.supervisor.lease().await?;
            *state = Some(self.refresh(&link, None).await?);
        }
        let catalog = state.as_mut().context("missing local catalog")?;
        Ok(if initialize {
            catalog.info.clone()
        } else {
            if let Some(recording) = catalog.pending.clone() {
                // A cancelled request may still be writing. Keep publication ordered even then.
                let guard = self.publishing.clone().lock_owned().await;
                let (dir, key) = (self.dir.clone(), self.key.clone());
                tokio::task::spawn_blocking(move || {
                    let _guard = guard;
                    catalog_cache::store(&dir, &key, None, &recording)
                })
                .await??;
                catalog.pending = None;
            }
            catalog.published = None;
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
                let mut fresh = self.refresh(&link, catalog.as_ref()).await?;
                if let Some(old) = catalog.take() {
                    let published = old.published.unwrap_or(old.tools);
                    if published != fresh.tools {
                        fresh.published = Some(published);
                    }
                }
                *catalog = Some(fresh);
            }
            let current = catalog.as_ref().context("missing local catalog")?;
            let tool = definition(&current.tools, name);
            if current
                .published
                .as_ref()
                .is_some_and(|old| definition(old, name) != tool)
            {
                return Ok(Err(
                    json!({"code":-32602,"message":"Tool definition changed. Refresh tools/list."}),
                ));
            }
            if tool.is_none() {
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
                let Some(version) = crate::mcp_version(&params["protocolVersion"]) else {
                    return Ok(Err(
                        json!({"code":-32602,"message":"protocolVersion must be a string"}),
                    ));
                };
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
                info["protocolVersion"] = json!(version);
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
