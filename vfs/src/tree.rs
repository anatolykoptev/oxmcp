// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
mod windows_names;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::catalog_budget::{CatalogBudget, Charged, Scoped};
use crate::tool_filter::ToolFilter;
use crate::{NamingPolicy, ScriptMode, ToolForm};

pub(crate) const ROOT: u64 = 1;
pub(crate) const MIME: &str = "user.mcp.mime_type";
pub(crate) const URI: &str = "user.mcp.uri";
pub(crate) const NAME: &str = "user.mcp.name";
pub(crate) const DESCRIPTION: &str = "user.mcp.description";
pub(crate) const FRONTMATTER: &str = "user.mcp.frontmatter";
pub(crate) const NAMESPACES: [&str; 3] = ["tools", "resources", "skills"];

impl NamingPolicy {
    /// Whether a named server needs the ~server- prefix at the mount root.
    pub fn reserves_server_name(self, name: &str) -> bool {
        match self {
            Self::Posix => NAMESPACES.contains(&name) || matches!(name, "search" | "status"),
            Self::Windows => NAMESPACES
                .iter()
                .chain(&["search.exe", "status"])
                .any(|fixed| fixed.eq_ignore_ascii_case(name)),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Resource {
    pub(crate) uri: String,
    pub(crate) digest: Option<String>,
    pub(crate) expected_size: Option<u64>,
}

#[derive(Clone, Debug)]
pub(crate) struct Tool {
    // Exact-size, so a tool keeps the memory an entry cost before its image became `Bytes`.
    pub(crate) name: Box<str>,
    pub(crate) executable: Executable,
}

pub(crate) const TOOL_DEFINITION: &str = "user.mcp.definition_sha256";

pub(crate) fn tool_definition(descriptor: &Value) -> Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(descriptor)?)
    ))
}

#[derive(Clone, Debug)]
pub(crate) struct Executable {
    /// What a reader gets. Whoever keeps these bytes keeps what they cost: the search script
    /// carries its own budget charge, so the charge outlives every tree and open handle that
    /// still holds the script.
    pub(crate) image: Bytes,
    // Only Windows names carry one. It sits behind a pointer so a POSIX entry stays the size it
    // was before the image became `Bytes`.
    pub(crate) descriptor: Option<Box<Arc<[u8]>>>,
}

impl Executable {
    fn script(bytes: Vec<u8>) -> Self {
        Self {
            image: bytes.into_boxed_slice().into(),
            descriptor: None,
        }
    }

    fn search(script: Vec<u8>, charge: Scoped) -> Self {
        Self {
            image: Bytes::from_owner(Charged::new(script, charge)),
            descriptor: None,
        }
    }

    fn image(image: &Arc<[u8]>, descriptor: Vec<u8>) -> Self {
        Self {
            image: Bytes::from_owner(Arc::clone(image)),
            descriptor: Self::descriptor(descriptor),
        }
    }

    pub(crate) fn descriptor(bytes: Vec<u8>) -> Option<Box<Arc<[u8]>>> {
        Some(Box::new(bytes.into()))
    }

    fn bytes(&self) -> usize {
        self.descriptor
            .as_ref()
            .map_or_else(|| self.image.len(), |bytes| bytes.len())
    }
}

/// One advertised file or directory, with its original MCP identity.
#[derive(Clone, Debug, Default)]
pub(crate) enum Kind {
    #[default]
    Directory,
    Resource(Resource),
    Tool(Tool),
    Search(Executable),
    Status,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Entry {
    pub(crate) kind: Kind,
    pub(crate) attrs: BTreeMap<&'static str, Vec<u8>>,
    pub(crate) size: u64,
}

impl Entry {
    /// Build a resource inode from its advertised identity and metadata.
    pub(crate) fn resource(uri: &str, desc: &Value) -> Self {
        let size = desc["size"].as_u64();
        let mime = desc["mimeType"].as_str();
        let kind = if mime == Some("inode/directory") {
            Kind::Directory
        } else {
            Kind::Resource(Resource {
                uri: uri.into(),
                digest: None,
                expected_size: None,
            })
        };
        let mut attrs = BTreeMap::from([(URI, uri.as_bytes().to_vec())]);
        for (field, attr) in [("name", NAME), ("description", DESCRIPTION)] {
            if let Some(text) = desc[field].as_str() {
                attrs.insert(attr, text.as_bytes().to_vec());
            }
        }
        if let Some(mime) = mime {
            attrs.insert(MIME, mime.as_bytes().to_vec());
        }
        Self {
            kind,
            attrs,
            size: size.unwrap_or(0),
        }
    }

    fn payload_bytes(&self) -> usize {
        let identity = match &self.kind {
            Kind::Directory => 0,
            Kind::Resource(resource) => {
                resource.uri.capacity() + resource.digest.as_ref().map_or(0, String::capacity)
            }
            Kind::Tool(tool) => tool.name.len() + tool.executable.bytes(),
            Kind::Search(executable) => executable.bytes(),
            Kind::Status => 0,
        };
        identity
            + self
                .attrs
                .values()
                .map(|v| size_of::<(&str, Vec<u8>)>() + v.capacity())
                .sum::<usize>()
    }
}

fn bounded(s: String) -> String {
    if s.len() <= 255 {
        s
    } else {
        format!("~sha256-{:x}", Sha256::digest(s.as_bytes()))
    }
}

fn qualified_alias(label: &str, name: &str) -> String {
    bounded(format!("{label}:{name}"))
}

/// Encode a remote name as one Linux path component. Tilde is reserved for driver markers.
pub(crate) fn component(s: &str) -> String {
    if s.is_empty() {
        return "~empty".into();
    }
    let mut out = String::new();
    if s.len() <= 255 {
        encode_bytes(s.as_bytes(), s != "." && s != "..", &mut out);
        return bounded(out);
    }
    // Percent encoding cannot shorten a component. Hash its original encoding
    // in fixed-sized chunks to preserve the on-disk name with bounded scratch.
    let mut hash = Sha256::new();
    for chunk in s.as_bytes().chunks(256) {
        out.clear();
        encode_bytes(chunk, true, &mut out);
        hash.update(out.as_bytes());
    }
    format!("~sha256-{:x}", hash.finalize())
}

fn encode_bytes(bytes: &[u8], allow_dot: bool, out: &mut String) {
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-') || (b == b'.' && allow_dot) {
            out.push(b as char);
        } else {
            write!(out, "%{b:02X}").unwrap();
        }
    }
}

/// Preserve URI spelling, authority, empty segments, query and fragment without URL normalization.
pub(crate) fn uri_path(uri: &str) -> Vec<String> {
    let Some((scheme, rest)) = uri.split_once(':') else {
        return vec!["~raw".into(), component(uri)];
    };
    let mut path = vec![component(scheme)];
    let rest = match rest.strip_prefix("//") {
        Some(s) => s,
        None => {
            path.push("~opaque".into());
            rest
        }
    };
    let (base, suffix) = rest.split_at(rest.find(['?', '#']).unwrap_or(rest.len()));
    let mut length = path.iter().map(|part| part.len() + 1).sum::<usize>();
    let mut segments = base.split('/').peekable();
    while let Some(segment) = segments.next() {
        let mut part = component(segment);
        if segments.peek().is_none() && !suffix.is_empty() {
            part = bounded(format!("{part}~suffix{}", component(suffix)));
        }
        length += part.len() + 1;
        if length > 3000 {
            // Stop before allocating every segment of an oversized URI.
            path.truncate(1);
            path.push(format!("~uri-{:x}", Sha256::digest(uri.as_bytes())));
            break;
        }
        path.push(part);
    }
    path
}

// Count projected path components before retaining their strings or expanding them
// into inodes. A conservative bound also limits temporary, unshared path keys.
const MAX_PROJECTED_NODES: usize = 262_144;

/// The budgets a server's collector began with, before any catalog build charged them.
#[derive(Clone, Copy)]
struct Start {
    nodes: usize,
    fixed_bytes: usize,
    servers: usize,
    index: usize,
}

/// What a mount's servers have set aside, since the mount began, for catalogs that changed
/// later. A server's entry replaces its earlier one, and each reservation is checked under one
/// lock against what the mount has left less the other servers' entries.
struct Grown {
    bytes: CatalogBudget,
    nodes: Arc<Mutex<usize>>,
    taken: Mutex<BTreeMap<usize, (usize, usize)>>,
    files: Mutex<BTreeMap<String, Arc<CacheFile>>>,
}

/// A server of the mount that reads a cache file. Held weakly: the server owns the collector
/// that owns this registry.
pub(crate) trait Reader: Send + Sync {
    /// Builds the catalog `recording` the way the next mount would for this server, and sets
    /// aside what it takes. `None` when the mount has no other server to share a budget with.
    fn reserve(
        &self,
        recording: &crate::mcp::Recording,
    ) -> futures::future::BoxFuture<'_, Result<Option<Growth>>>;
}

/// The servers of a mount that read one cache file, and the lock that serializes replacing it.
#[derive(Default)]
pub(crate) struct CacheFile {
    pub(crate) publishing: Arc<tokio::sync::Mutex<()>>,
    readers: Mutex<Vec<std::sync::Weak<dyn Reader>>>,
}

impl CacheFile {
    /// The servers that read the file and are still part of the mount.
    pub(crate) fn readers(&self) -> Vec<Arc<dyn Reader>> {
        self.readers
            .lock()
            .unwrap()
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .collect()
    }
}

/// Bytes and nodes set aside for one server's changed catalog. Until `commit` the server keeps
/// the larger of its old and new entry, so nothing another server takes meanwhile is lost if
/// the write fails; dropped before `commit`, it restores the old entry.
pub(crate) struct Growth {
    grown: Arc<Grown>,
    server: usize,
    before: Option<(usize, usize)>,
    target: (usize, usize),
    committed: bool,
}

impl Growth {
    pub(crate) fn commit(mut self) {
        self.committed = true;
        self.grown
            .taken
            .lock()
            .unwrap()
            .insert(self.server, self.target);
    }
}

impl Drop for Growth {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut taken = self.grown.taken.lock().unwrap();
        match self.before {
            Some(before) => taken.insert(self.server, before),
            None => taken.remove(&self.server),
        };
    }
}

pub(crate) struct Paths {
    paths: BTreeMap<Vec<String>, usize>,
    entries: Vec<Entry>,
    pub(crate) bytes: CatalogBudget,
    remaining: Arc<Mutex<usize>>,
    nodes: Arc<Mutex<usize>>,
    projections: usize,
    naming: NamingPolicy,
    pub(crate) mode: ScriptMode,
    windows_prefix: usize,
    windows_skill_roots: BTreeMap<usize, String>,
    start: Start,
    grown: Arc<Grown>,
}

/// The bytes and projected nodes one catalog build attempt took from the budgets its
/// mount shares. Releasing returns them when the attempt is discarded.
pub(crate) struct Reservation {
    bytes: CatalogBudget,
    remaining: Arc<Mutex<usize>>,
    nodes: Arc<Mutex<usize>>,
}

impl Reservation {
    #[cfg(test)]
    pub(crate) fn remaining_nodes(&self) -> usize {
        *self.remaining.lock().unwrap()
    }

    /// The projected nodes this attempt has taken so far.
    pub(crate) fn nodes(&self) -> usize {
        *self.nodes.lock().unwrap()
    }

    pub(crate) fn release(&self) {
        self.bytes.refund();
        let mut nodes = self.nodes.lock().unwrap();
        let mut remaining = self.remaining.lock().unwrap();
        *remaining = remaining.saturating_add(*nodes);
        *nodes = 0;
    }
}

impl Paths {
    pub(crate) fn for_mount_options<'a>(
        servers: usize,
        names: impl Iterator<Item = &'a str> + Clone,
        naming: NamingPolicy,
        tools: &ToolForm,
    ) -> Result<Vec<Self>> {
        ensure!(
            matches!(
                (naming, tools),
                (NamingPolicy::Posix, ToolForm::Bash { .. })
                    | (NamingPolicy::Windows, ToolForm::Executable(_))
            ),
            "tool form must match the naming policy"
        );
        let named = names.clone().next().is_some();
        let scoped_search = if naming == NamingPolicy::Windows && named {
            servers
        } else {
            0
        };
        let node_limit = MAX_PROJECTED_NODES
            .checked_sub(scoped_search)
            .context("catalog exceeds projected node limit")?;
        let mut paths = Self::with_limit(servers, named, node_limit)?;
        if let ToolForm::Executable(image) = tools {
            paths[0].bytes.charge_fixed(image.len())?;
            let published = windows_names::servers(names)?;
            for (index, path) in paths.iter_mut().enumerate() {
                path.start.fixed_bytes = image.len();
                path.naming = naming;
                if let Some((_, directory)) = published.get(index) {
                    path.windows_prefix = windows_names::units(directory) + 1;
                }
            }
        }
        Ok(paths)
    }

    #[cfg(test)]
    pub(crate) fn for_mount(servers: usize, named: bool) -> Result<Vec<Self>> {
        Self::with_limit(servers, named, MAX_PROJECTED_NODES)
    }

    fn with_limit(servers: usize, named: bool, limit: usize) -> Result<Vec<Self>> {
        // Each backend gets a root. Named mounts add a merged root. All mounts add search.
        let remaining = limit
            .checked_sub(servers)
            .and_then(|n| n.checked_sub(1 + usize::from(named)))
            .context("catalog exceeds projected node limit")?;
        let remaining_nodes = remaining;
        let remaining = Arc::new(Mutex::new(remaining));
        let bytes = CatalogBudget::default();
        let grown = Arc::new(Grown {
            bytes: bytes.clone(),
            nodes: Arc::clone(&remaining),
            taken: Mutex::default(),
            files: Mutex::default(),
        });
        Ok((0..servers)
            .map(|index| Self {
                paths: BTreeMap::new(),
                entries: Vec::new(),
                bytes: bytes.child(),
                remaining: remaining.clone(),
                nodes: Arc::default(),
                projections: if named { 2 } else { 1 },
                naming: NamingPolicy::Posix,
                mode: ScriptMode::Bash,
                windows_prefix: 0,
                windows_skill_roots: BTreeMap::new(),
                start: Start {
                    nodes: remaining_nodes,
                    fixed_bytes: 0,
                    servers,
                    index,
                },
                grown: Arc::clone(&grown),
            })
            .collect())
    }

    pub(crate) fn reservation(&self) -> Reservation {
        Reservation {
            bytes: self.bytes.clone(),
            remaining: Arc::clone(&self.remaining),
            nodes: Arc::clone(&self.nodes),
        }
    }

    /// A fresh collector for replaying a recorded catalog: it draws on the byte pool
    /// and the node budget of the discovery that failed, with reservations of its own.
    pub(crate) fn for_replay(&self) -> Paths {
        Paths {
            paths: BTreeMap::new(),
            entries: Vec::new(),
            bytes: self.bytes.child(),
            remaining: Arc::clone(&self.remaining),
            nodes: Arc::default(),
            projections: self.projections,
            naming: self.naming,
            mode: self.mode,
            windows_prefix: self.windows_prefix,
            windows_skill_roots: BTreeMap::new(),
            start: self.start,
            grown: Arc::clone(&self.grown),
        }
    }

    /// A fresh collector with the budgets this one began with: the byte pool and node budget
    /// the mount has charged since are not shared, so a later fetch is limited on its own.
    pub(crate) fn restarted(&self) -> Result<Paths> {
        let bytes = CatalogBudget::default();
        bytes.charge_fixed(self.start.fixed_bytes)?;
        Ok(Paths {
            paths: BTreeMap::new(),
            entries: Vec::new(),
            bytes: bytes.child(),
            remaining: Arc::new(Mutex::new(self.start.nodes)),
            nodes: Arc::default(),
            projections: self.projections,
            naming: self.naming,
            mode: self.mode,
            windows_prefix: self.windows_prefix,
            windows_skill_roots: BTreeMap::new(),
            start: self.start,
            grown: Arc::clone(&self.grown),
        })
    }

    /// How many servers the mount this collector was made for has.
    pub(crate) fn mount_servers(&self) -> usize {
        self.start.servers
    }

    /// Sets aside `bytes` and `nodes` for this server's changed catalog, in place of what it set
    /// aside before. They must fit what the mount has left after the other servers' changed
    /// catalogs; if they do not, nothing changes.
    pub(crate) fn reserve_growth(&self, bytes: usize, nodes: usize) -> Result<Growth> {
        let server = self.start.index;
        let mut taken = self.grown.taken.lock().unwrap();
        let (others_bytes, others_nodes) = taken
            .iter()
            .filter(|(index, _)| **index != server)
            .fold((0, 0), |(bytes, nodes), (_, (more_bytes, more_nodes))| {
                (bytes + more_bytes, nodes + more_nodes)
            });
        let left_bytes = self.grown.bytes.remaining().saturating_sub(others_bytes);
        let left_nodes = self
            .grown
            .nodes
            .lock()
            .unwrap()
            .saturating_sub(others_nodes);
        ensure!(
            bytes <= left_bytes && nodes <= left_nodes,
            "the catalog needs {bytes} bytes and {nodes} projected nodes; the mount has {left_bytes} bytes and {left_nodes} nodes left after the other servers' changed catalogs"
        );
        let before = taken.get(&server).copied();
        let held = before.map_or((bytes, nodes), |(old_bytes, old_nodes)| {
            (bytes.max(old_bytes), nodes.max(old_nodes))
        });
        taken.insert(server, held);
        Ok(Growth {
            grown: Arc::clone(&self.grown),
            server,
            before,
            target: (bytes, nodes),
            committed: false,
        })
    }

    /// Registers a server that reads the cache file `file` and returns the file's record.
    pub(crate) fn register(
        &self,
        file: &str,
        reader: std::sync::Weak<dyn Reader>,
    ) -> Arc<CacheFile> {
        let mut files = self.grown.files.lock().unwrap();
        let record = Arc::clone(files.entry(file.to_owned()).or_default());
        record.readers.lock().unwrap().push(reader);
        record
    }

    /// What this server has set aside for a changed catalog.
    #[cfg(test)]
    pub(crate) fn taken(&self) -> Option<(usize, usize)> {
        self.grown
            .taken
            .lock()
            .unwrap()
            .get(&self.start.index)
            .copied()
    }

    /// Leaves the mount only `bytes` and `nodes` for catalogs that change after it began.
    #[cfg(test)]
    pub(crate) fn leave(&self, bytes: usize, nodes: usize) {
        let pool = &self.grown.bytes;
        pool.charge_fixed(pool.remaining() - bytes).unwrap();
        *self.grown.nodes.lock().unwrap() = nodes;
    }

    /// The same collector, restarting with only `remaining` bytes of the pool left.
    #[cfg(test)]
    pub(crate) fn tightened(mut self, remaining: usize) -> Self {
        self.start.fixed_bytes = CatalogBudget::default().remaining() - remaining;
        self
    }

    pub(crate) fn naming(&self) -> NamingPolicy {
        self.naming
    }

    pub(crate) fn json_bytes(&self, value: &Value) -> Result<Vec<u8>> {
        self.bytes
            .write_bytes(|out| Ok(serde_json::to_writer(out, value)?))
    }

    fn tool_entry(
        &self,
        name: &str,
        desc: &Value,
        tools: &ToolForm,
        command: &str,
        filter: &ToolFilter,
    ) -> Result<Entry> {
        let (executable, mime): (_, &[u8]) = match tools {
            ToolForm::Bash {
                helper,
                interpreter,
            } => {
                let available = self
                    .bytes
                    .remaining()
                    .saturating_sub(crate::tool::TOOL_SCRIPT.len())
                    .saturating_sub(crate::tool::tool_shebang_len(
                        helper,
                        interpreter,
                        self.mode != ScriptMode::Bash,
                    ));
                crate::tool::quoted_len(helper.as_os_str().as_encoded_bytes(), available)
                    .context("catalog exceeds mount byte limit")?;
                (
                    Executable::script(crate::tool::script(
                        helper,
                        interpreter,
                        self.mode != ScriptMode::Bash,
                        name,
                        desc,
                        filter.read_only,
                    )),
                    b"text/x-shellscript",
                )
            }
            ToolForm::Executable(image) => {
                let descriptor = crate::tool::descriptor(name, command, desc)?;
                (
                    Executable::image(image, descriptor),
                    b"application/vnd.microsoft.portable-executable",
                )
            }
        };
        let mut attrs = BTreeMap::from([(NAME, name.as_bytes().to_vec()), (MIME, mime.to_vec())]);
        attrs.insert(TOOL_DEFINITION, tool_definition(desc)?.into_bytes());
        if self.naming == NamingPolicy::Posix {
            attrs.insert(
                "user.mcp.input_schema",
                self.json_bytes(&desc["inputSchema"])?,
            );
            if let Some(schema) = desc.get("outputSchema") {
                attrs.insert("user.mcp.output_schema", self.json_bytes(schema)?);
            }
        }
        if let Some(text) = desc["description"].as_str() {
            attrs.insert(DESCRIPTION, text.as_bytes().to_vec());
        }
        Ok(Entry {
            kind: Kind::Tool(Tool {
                name: name.into(),
                executable,
            }),
            attrs,
            ..Entry::default()
        })
    }

    /// Build an executable inode and retain Linux's wire schemas as extended attributes.
    pub(crate) fn add_tool(
        &mut self,
        name: &str,
        desc: &Value,
        tools: &ToolForm,
        filter: &ToolFilter,
    ) -> Result<()> {
        let command = match self.naming {
            NamingPolicy::Posix => component(name),
            NamingPolicy::Windows => windows_names::tool(
                name,
                windows_names::MAX_PATH - self.windows_prefix - "tools/".len(),
            ),
        };
        let entry = self.tool_entry(name, desc, tools, &command, filter)?;
        self.insert(vec!["tools".into(), command], entry)
    }

    pub(crate) fn resource_path(&self, uri: &str) -> Vec<String> {
        match self.naming {
            NamingPolicy::Posix => {
                let mut path = vec!["resources".into()];
                path.extend(uri_path(uri));
                path
            }
            NamingPolicy::Windows => {
                // Reserve room for a prefix file moved into its own ~value child.
                windows_names::resource_path(
                    uri,
                    windows_names::MAX_PATH - self.windows_prefix - "/~value".len(),
                )
            }
        }
    }

    fn project_windows_skills(&mut self) -> Result<Vec<usize>> {
        if self.naming != NamingPolicy::Windows {
            return Ok(Vec::new());
        }
        let limit = windows_names::MAX_PATH - self.windows_prefix;
        let entries = std::mem::take(&mut self.entries);
        let roots = std::mem::take(&mut self.windows_skill_roots);
        let mut skills = BTreeMap::<_, Vec<_>>::new();
        for (id, resource) in entries.iter().enumerate() {
            let Some(uri) = resource
                .attrs
                .get(URI)
                .and_then(|uri| std::str::from_utf8(uri).ok())
            else {
                continue;
            };
            let root = roots
                .get(&id)
                .map(String::as_str)
                .or_else(|| windows_names::legacy_skill_root(uri));
            let Some(root) = root else { continue };
            let relative = windows_names::skill_relative(uri, root, limit)?;
            self.bytes.charge(
                size_of::<(usize, Vec<String>)>()
                    + relative.capacity() * size_of::<String>()
                    + relative.iter().map(String::capacity).sum::<usize>(),
            )?;
            skills.entry(root).or_default().push((relative, id));
        }
        let mut ids = Vec::new();
        for (root, mut members) in skills {
            members.sort_unstable();
            let tail = windows_names::skill_tail(&members, 0, &|id| {
                !matches!(entries[id].kind, Kind::Directory)
            })?;
            let prefix = windows_names::skill_root(root, limit.saturating_sub(tail));
            for (relative, id) in members {
                let mut alias = prefix.clone();
                alias.extend(relative);
                ensure!(self.path_id(alias, id)? == id, "conflicting skill path");
                ids.push(id);
            }
        }
        self.entries = entries;
        Ok(ids)
    }

    pub(crate) fn get(&self, path: &[String]) -> Option<&Entry> {
        self.paths.get(path).map(|&id| &self.entries[id])
    }

    pub(crate) fn insert(&mut self, path: Vec<String>, entry: Entry) -> Result<()> {
        self.store(path, entry)?;
        Ok(())
    }

    fn store(&mut self, path: Vec<String>, entry: Entry) -> Result<usize> {
        // A metadata update replaces the single record shared by both paths.
        self.bytes
            .charge(size_of::<Entry>() + entry.payload_bytes())?;
        let id = self.path_id(path, self.entries.len())?;
        if id == self.entries.len() {
            self.entries.push(entry);
        } else {
            if self.naming == NamingPolicy::Windows {
                let previous = &self.entries[id];
                let key = if matches!(entry.kind, Kind::Tool(_)) {
                    NAME
                } else {
                    URI
                };
                ensure!(
                    previous.attrs.get(key) == entry.attrs.get(key),
                    "conflicting Windows catalog paths"
                );
            }
            self.entries[id] = entry;
        }
        Ok(id)
    }

    fn path_id(&mut self, path: Vec<String>, new_id: usize) -> Result<usize> {
        let path_bytes = path.capacity() * size_of::<String>()
            + path.iter().map(String::capacity).sum::<usize>();
        self.bytes.charge(path_bytes + size_of::<usize>())?;
        match self.paths.entry(path) {
            std::collections::btree_map::Entry::Occupied(slot) => Ok(*slot.get()),
            std::collections::btree_map::Entry::Vacant(slot) => {
                // A path reserves its ancestors, a possible ~value, and the
                // named mount's merged projection. A path may also be a hard link.
                let cost = (slot.key().len() + 1) * self.projections;
                let mut remaining = self.remaining.lock().unwrap();
                *remaining = remaining
                    .checked_sub(cost)
                    .context("catalog exceeds projected node limit")?;
                let mut nodes = self.nodes.lock().unwrap();
                *nodes = nodes.saturating_add(cost);
                slot.insert(new_id);
                Ok(new_id)
            }
        }
    }
}

/// Add a resource to its ordinary namespace and mirror skill:// files under skills/.
pub(crate) fn add_resource(paths: &mut Paths, uri: &str, entry: Entry) -> Result<()> {
    insert_resource(
        paths,
        uri,
        entry,
        paths.naming == NamingPolicy::Posix && uri.starts_with("skill://"),
        None,
    )
}

/// Project extension-declared skills using native URI schemes without colliding with skill:// names.
pub(crate) fn add_skill_file(
    paths: &mut Paths,
    uri: &str,
    entry: Entry,
    root: Option<&str>,
) -> Result<()> {
    insert_resource(paths, uri, entry, true, root)
}

fn insert_resource(
    paths: &mut Paths,
    uri: &str,
    entry: Entry,
    show_skill: bool,
    root: Option<&str>,
) -> Result<()> {
    let path = paths.resource_path(uri);
    let alias = if show_skill && paths.naming == NamingPolicy::Posix {
        let mut alias = vec!["skills".into()];
        if uri.starts_with("skill://") {
            alias.extend_from_slice(&path[2..]);
        } else {
            alias.push("~scheme".into());
            alias.extend_from_slice(&path[1..]);
        }
        Some(alias)
    } else {
        None
    };
    let id = paths.store(path, entry)?;
    if let Some(alias) = alias {
        ensure!(paths.path_id(alias, id)? == id, "conflicting skill path");
    }
    if show_skill
        && paths.naming == NamingPolicy::Windows
        && let Some(root) = root.or_else(|| windows_names::legacy_skill_root(uri))
    {
        paths
            .bytes
            .charge(size_of::<(usize, String)>() + root.len())?;
        paths.windows_skill_roots.insert(id, root.into());
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Node {
    pub(crate) parent: u64,
    pub(crate) nlink: u32,
    pub(crate) server: usize,
    pub(crate) entry: Entry,
    // In listing order: the first `sorted` are in name order, the rest are what grafts added.
    pub(crate) children: Vec<(String, u64)>,
    sorted: u32,
}

impl Node {
    pub(crate) fn child(&self, name: &str) -> Option<u64> {
        let (sorted, added) = self.children.split_at(self.sorted as usize);
        match sorted.binary_search_by(|(key, _)| key.as_str().cmp(name)) {
            Ok(index) => Some(sorted[index].1),
            Err(_) => added
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, ino)| *ino),
        }
    }

    fn is_directory(&self) -> bool {
        matches!(self.entry.kind, Kind::Directory)
    }

    fn sort_children(&mut self) {
        self.children
            .sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        self.sorted = self.children.len() as u32;
    }
}

#[derive(Clone)]
pub(crate) struct Tree {
    nodes: Vec<Node>,
    bytes: CatalogBudget,
    naming: NamingPolicy,
    windows_skill_files: BTreeSet<u64>,
    // The directory inode and the alias prefix of each server in a merged tree.
    roots: Vec<u64>,
    labels: Vec<String>,
}

impl Tree {
    /// Assign stable inode numbers for a mounted catalog, relocating prefix files to ~value.
    pub(crate) fn build(mut paths: Paths) -> Result<Self> {
        let skill_files = paths.project_windows_skills()?;
        let mut tree = Self::empty(paths.bytes, paths.naming)?;
        let mut entries = paths.entries;
        // A nonzero ino means the record moved into the tree on its first path.
        tree.bytes.charge(entries.len() * size_of::<u64>())?;
        let mut inodes = vec![0; entries.len()];
        let mut paths = paths.paths.into_iter().peekable();
        // The paths are ordered, so only the current branch needs a prefix stack.
        let mut parents: Vec<(String, u64)> = Vec::new();
        while let Some((mut path, id)) = paths.next() {
            ensure!(!path.is_empty(), "empty catalog path");
            let directory = if let Some(origin) = tree.node(inodes[id]) {
                origin.is_directory()
            } else {
                matches!(entries[id].kind, Kind::Directory)
            };
            if !directory
                && paths
                    .peek()
                    .is_some_and(|(next, _)| next.starts_with(&path))
            {
                path.push("~value".into());
            }
            let name = path.pop().context("empty catalog path")?;
            let shared = parents
                .iter()
                .zip(&path)
                .take_while(|((previous, _), part)| previous == *part)
                .count();
            parents.truncate(shared);
            let mut parent = parents.last().map_or(ROOT, |(_, ino)| *ino);
            for part in path.into_iter().skip(shared) {
                parent = tree.add_node(parent, part.clone(), Entry::default())?;
                parents.push((part, parent));
            }
            let directory_name = directory.then(|| name.clone());
            let ino = if inodes[id] == 0 {
                let ino = tree.add_node(parent, name, std::mem::take(&mut entries[id]))?;
                inodes[id] = ino;
                ino
            } else {
                tree.link_entry(parent, name, inodes[id])?
            };
            if let Some(name) = directory_name {
                parents.push((name, ino));
            }
        }
        for node in &mut tree.nodes {
            node.sort_children();
        }
        if !skill_files.is_empty() {
            tree.bytes.charge(skill_files.len() * size_of::<u64>())?;
            tree.windows_skill_files
                .extend(skill_files.into_iter().map(|id| inodes[id]));
        }
        Ok(tree)
    }

    /// Import server trees, then hard-link their files into the merged namespaces.
    pub(crate) fn merge(servers: Vec<(String, Tree)>) -> Result<Self> {
        let mut tree = Self::import(servers)?;
        tree.alias_namespaces()?;
        tree.nodes[0].sort_children();
        Ok(tree)
    }

    /// Import server trees below a directory for each server, without the merged namespaces.
    pub(crate) fn import(servers: Vec<(String, Tree)>) -> Result<Self> {
        let bytes = servers
            .first()
            .context("missing server tree")?
            .1
            .bytes
            .clone();
        let naming = servers[0].1.naming;
        let mut tree = Self::empty(bytes, naming)?;
        let published = if naming == NamingPolicy::Windows {
            windows_names::servers(servers.iter().map(|(name, _)| name.as_str()))?
        } else {
            Vec::new()
        };
        let mut labels = Vec::with_capacity(servers.len());
        let mut roots = Vec::with_capacity(servers.len());
        let mut names = BTreeSet::new();
        for (server, (name, source)) in servers.into_iter().enumerate() {
            ensure!(!name.is_empty(), "server name cannot be empty");
            let (label, directory) = published.get(server).cloned().unwrap_or_else(|| {
                let label = component(&name);
                let directory = if NamingPolicy::Posix.reserves_server_name(&name) {
                    format!("~server-{name}")
                } else {
                    label.clone()
                };
                (label, directory)
            });
            ensure!(
                names.insert(directory.clone()),
                "duplicate server name: {name}"
            );
            let offset = tree.nodes.len() as u64;
            let root = offset + ROOT;
            tree.link(ROOT, directory, root)?;
            tree.nodes[0].nlink += 1;
            labels.push(label);
            roots.push(root);
            tree.windows_skill_files.extend(
                source
                    .windows_skill_files
                    .into_iter()
                    .map(|ino| ino + offset),
            );
            tree.nodes.extend(
                source
                    .nodes
                    .into_iter()
                    .enumerate()
                    .map(|(index, mut node)| {
                        node.server = server;
                        node.parent = if index == 0 {
                            ROOT
                        } else {
                            node.parent + offset
                        };
                        for (_, child) in &mut node.children {
                            *child += offset;
                        }
                        node
                    }),
            );
        }
        tree.roots = roots;
        tree.labels = labels;
        Ok(tree)
    }

    /// Hard-link the files of every server into the merged namespaces, in server order.
    fn alias_namespaces(&mut self) -> Result<()> {
        let (naming, roots, labels) = (self.naming, self.roots.clone(), self.labels.clone());
        for namespace in NAMESPACES {
            let origins: Vec<_> = roots
                .iter()
                .filter_map(|&root| self.node(root)?.child(namespace))
                .collect();
            if origins.is_empty() {
                continue;
            }
            let root = self.add_node(ROOT, namespace.into(), Entry::default())?;
            let mut pending = vec![(root, origins)];
            while let Some((parent, origins)) = pending.pop() {
                if let [origin] = origins.as_slice() {
                    let origin = (origin - ROOT) as usize;
                    for index in 0..self.nodes[origin].children.len() {
                        let (name, ino) = self.nodes[origin].children[index].clone();
                        self.add_alias(parent, name, &[ino], &mut pending)?;
                    }
                    continue;
                }
                let mut children = BTreeMap::<String, Vec<u64>>::new();
                for origin in origins {
                    for (name, ino) in &self.nodes[(origin - ROOT) as usize].children {
                        children.entry(name.clone()).or_default().push(*ino);
                    }
                }
                for (name, origins) in children {
                    let conflict = origins.len() > 1
                        && !origins.iter().all(|&ino| self.mergeable(ino, namespace));
                    if conflict {
                        for ino in origins {
                            let label = &labels[self.nodes[(ino - ROOT) as usize].server];
                            if naming == NamingPolicy::Windows {
                                let alias = format!("{label}~{name}");
                                if matches!(self.node(ino).unwrap().entry.kind, Kind::Tool(_)) {
                                    let child = self.clone_windows_tool(parent, ino, &alias)?;
                                    self.link(parent, alias, child)?;
                                } else {
                                    self.add_alias(parent, alias, &[ino], &mut pending)?;
                                }
                            } else {
                                let name = qualified_alias(label, &name);
                                self.add_alias(parent, name, &[ino], &mut pending)?;
                            }
                        }
                    } else {
                        self.add_alias(parent, name, &origins, &mut pending)?;
                    }
                }
                self.nodes[(parent - ROOT) as usize].sort_children();
            }
        }
        Ok(())
    }

    pub(crate) fn empty(bytes: CatalogBudget, naming: NamingPolicy) -> Result<Self> {
        bytes.charge(size_of::<Node>())?;
        Ok(Self {
            nodes: vec![Node {
                parent: ROOT,
                nlink: 2,
                server: 0,
                entry: Entry::default(),
                children: Vec::new(),
                sorted: 0,
            }],
            bytes,
            naming,
            windows_skill_files: BTreeSet::new(),
            roots: Vec::new(),
            labels: Vec::new(),
        })
    }

    fn add_node(&mut self, parent: u64, name: String, entry: Entry) -> Result<u64> {
        let ino = self.nodes.len() as u64 + ROOT;
        self.bytes.charge(size_of::<Node>())?;
        self.link(parent, name, ino)?;
        let parent_node = &mut self.nodes[(parent - ROOT) as usize];
        let nlink = if matches!(entry.kind, Kind::Directory) {
            parent_node.nlink += 1;
            2
        } else {
            1
        };
        self.nodes.push(Node {
            parent,
            nlink,
            server: 0,
            entry,
            children: Vec::new(),
            sorted: 0,
        });
        Ok(ino)
    }

    fn link(&mut self, parent: u64, name: String, ino: u64) -> Result<()> {
        self.bytes
            .charge(size_of::<(String, u64)>() + name.capacity())?;
        self.nodes[(parent - ROOT) as usize]
            .children
            .push((name, ino));
        Ok(())
    }

    fn add_alias(
        &mut self,
        parent: u64,
        name: String,
        origins: &[u64],
        pending: &mut Vec<(u64, Vec<u64>)>,
    ) -> Result<()> {
        // Multiple non-conflicting origins are structural directories.
        let child = match origins {
            [one] => self.link_entry(parent, name, *one)?,
            _ => self.add_node(parent, name, Entry::default())?,
        };
        if self.nodes[(child - ROOT) as usize].is_directory() {
            pending.push((child, origins.to_vec()));
        }
        Ok(())
    }

    /// Link files to their existing inode. Each directory has its own parent
    /// and child list, even when the server advertised metadata for it.
    fn link_entry(&mut self, parent: u64, name: String, ino: u64) -> Result<u64> {
        let origin = &self.nodes[(ino - ROOT) as usize];
        if origin.is_directory() {
            self.bytes.charge(origin.entry.payload_bytes())?;
            self.add_node(parent, name, origin.entry.clone())
        } else {
            self.link(parent, name, ino)?;
            // Settling a progressive mount also reserves aliases for removed tools.
            // Only their server can make those links visible again.
            if self.visible(ino) {
                self.nodes[(ino - ROOT) as usize].nlink += 1;
            }
            Ok(ino)
        }
    }

    pub(crate) fn child(&self, node: &Node, name: &str) -> Option<u64> {
        match self.naming {
            NamingPolicy::Posix => node.child(name),
            NamingPolicy::Windows => Self::windows_child(node, name).map(|(_, ino)| ino),
        }
        .filter(|&ino| self.visible(ino))
    }

    pub(crate) fn visible(&self, ino: u64) -> bool {
        self.nodes[(ino - ROOT) as usize].nlink != 0
    }

    pub(crate) fn windows_child<'a>(node: &'a Node, name: &str) -> Option<(&'a str, u64)> {
        let index = node
            .children
            .binary_search_by(|(key, _)| windows_names::cmp(key, name))
            .ok()?;
        let (published, ino) = &node.children[index];
        Some((published, *ino))
    }

    fn clone_windows_tool(&mut self, parent: u64, original: u64, name: &str) -> Result<u64> {
        let source = self.node(original).unwrap();
        let server = source.server;
        let mut entry = source.entry.clone();
        let Kind::Tool(tool) = &mut entry.kind else {
            unreachable!()
        };
        let descriptor = tool.executable.descriptor.as_ref().unwrap();
        tool.executable.descriptor =
            Executable::descriptor(crate::tool::rename_descriptor(descriptor, name)?);
        self.bytes
            .charge(size_of::<Node>() + size_of::<Entry>() + entry.payload_bytes())?;
        let ino = self.nodes.len() as u64 + ROOT;
        self.nodes.push(Node {
            parent,
            server,
            entry,
            nlink: 1,
            children: Vec::new(),
            sorted: 0,
        });
        Ok(ino)
    }

    fn windows_namespace<'a>(namespace: Option<&'a str>, name: &str) -> Option<&'a str> {
        namespace.or_else(|| NAMESPACES.into_iter().find(|fixed| *fixed == name))
    }

    fn min_tail(&self, tails: &mut [usize], ino: u64, namespace: Option<&str>) -> Result<usize> {
        let mut children: Vec<_> = self.node(ino).unwrap().children.iter().collect();
        let in_skills = namespace == Some("skills");
        children.sort_by_key(|(name, _)| !windows_names::manifest_priority(name, in_skills));
        let originals = children
            .iter()
            .map(|(name, _)| name.to_ascii_lowercase())
            .collect();
        let mut occupied = BTreeSet::new();
        let mut tail = 0;
        for (original, child) in children {
            let tool = matches!(self.node(*child).unwrap().entry.kind, Kind::Tool(_));
            let name = windows_names::unique(
                original,
                original.clone(),
                windows_names::MAX_COMPONENT,
                tool,
                &mut occupied,
                &originals,
            )?;
            tail = tail.max(
                1 + windows_names::min_units(&name, tool)
                    + self.min_tail(tails, *child, Self::windows_namespace(namespace, original))?,
            );
        }
        tails[(ino - ROOT) as usize] = tail;
        Ok(tail)
    }

    fn publish_windows(
        &mut self,
        ino: u64,
        prefix: usize,
        tails: &[usize],
        namespace: Option<&str>,
    ) -> Result<()> {
        let index = (ino - ROOT) as usize;
        let mut children = std::mem::take(&mut self.nodes[index].children);
        let originals = children
            .iter()
            .map(|(name, _)| name.to_ascii_lowercase())
            .collect();
        let mut occupied = BTreeSet::new();
        let in_skills = namespace == Some("skills");
        children.sort_unstable_by(|(name, a), (other, b)| {
            windows_names::manifest_priority(other, in_skills)
                .cmp(&windows_names::manifest_priority(name, in_skills))
                .then(name.cmp(other))
                .then(a.cmp(b))
        });
        for (original, child) in &mut children {
            let child_index = (*child - ROOT) as usize;
            let with_slash = prefix + usize::from(ino != ROOT);
            let limit = windows_names::MAX_PATH.saturating_sub(with_slash + tails[child_index]);
            let tool = matches!(self.nodes[child_index].entry.kind, Kind::Tool(_));
            let name = windows_names::shorten(original, limit, tool);
            let name =
                windows_names::unique(original, name, limit, tool, &mut occupied, &originals)?;
            if *original != name {
                self.bytes
                    .charge(name.capacity().saturating_sub(original.capacity()))?;
                if tool {
                    if self.nodes[child_index].nlink > 1 {
                        *child = self.clone_windows_tool(ino, *child, &name)?;
                        self.nodes[child_index].nlink -= 1;
                    } else {
                        let Kind::Tool(tool) = &mut self.nodes[child_index].entry.kind else {
                            unreachable!()
                        };
                        let descriptor = tool.executable.descriptor.as_ref().unwrap();
                        let updated = crate::tool::rename_descriptor(descriptor, &name)?;
                        self.bytes
                            .charge(updated.len().saturating_sub(descriptor.len()))?;
                        tool.executable.descriptor = Executable::descriptor(updated);
                    }
                }
            }
            if self.nodes[child_index].is_directory() {
                self.publish_windows(
                    *child,
                    with_slash + windows_names::units(&name),
                    tails,
                    Self::windows_namespace(namespace, original),
                )?;
            }
            *original = name;
        }
        children.sort_unstable_by(|(left, _), (right, _)| windows_names::cmp(left, right));
        self.nodes[index].children = children;
        Ok(())
    }

    pub(crate) fn finish(&mut self, tools: &ToolForm) -> Result<()> {
        let ToolForm::Executable(image) = tools else {
            let ToolForm::Bash {
                helper,
                interpreter,
            } = tools
            else {
                unreachable!()
            };
            self.add_search(helper, interpreter)?;
            self.nodes[0].sort_children();
            return Ok(());
        };
        self.bytes.charge(self.nodes.len() * size_of::<usize>())?;
        let mut tails = vec![0; self.nodes.len()];
        self.min_tail(&mut tails, ROOT, None)?;
        self.publish_windows(ROOT, 0, &tails, None)?;
        let server_roots: Vec<_> = self.nodes[0]
            .children
            .iter()
            .filter(|(name, ino)| {
                !NAMESPACES.contains(&name.as_str())
                    && self.nodes[(ino - ROOT) as usize].is_directory()
            })
            .cloned()
            .collect();
        for (name, root) in server_roots {
            self.add_windows_search(root, &format!("{name}/"), image)?;
        }
        self.add_windows_search(ROOT, "", image)
    }

    fn add_windows_search(&mut self, root: u64, prefix: &str, image: &Arc<[u8]>) -> Result<()> {
        let descriptor = crate::search::descriptor(self, root, prefix, &self.bytes)?;
        self.add_node(
            root,
            "search.exe".into(),
            Entry {
                kind: Kind::Search(Executable::image(image, descriptor)),
                ..Entry::default()
            },
        )?;
        self.nodes[(root - ROOT) as usize]
            .children
            .sort_by(|(left, _), (right, _)| windows_names::cmp(left, right));
        Ok(())
    }

    pub(crate) fn node(&self, ino: u64) -> Option<&Node> {
        self.nodes.get(usize::try_from(ino.checked_sub(1)?).ok()?)
    }

    pub(crate) fn is_windows_skill_file(&self, ino: u64) -> bool {
        self.windows_skill_files.contains(&ino)
    }

    /// Add the root `status` file. Its bytes are rendered when it is opened.
    pub(crate) fn add_status(&mut self) -> Result<u64> {
        let ino = self.add_node(
            ROOT,
            "status".into(),
            Entry {
                kind: Kind::Status,
                ..Entry::default()
            },
        )?;
        self.nodes[0].sort_children();
        Ok(ino)
    }

    /// The directory inode of a server: the mount root unless the mount merges several servers.
    pub(crate) fn server_root(&self, server: usize) -> u64 {
        self.roots.get(server).copied().unwrap_or(ROOT)
    }

    // Keep the original inode and definition even across removal and reappearance.
    // An old script, descriptor or unqualified alias must never select a different tool.
    pub(crate) fn refresh_tools<'a>(
        &self,
        server: usize,
        entries: impl Iterator<Item = &'a Value>,
        filter: &ToolFilter,
        template: &Paths,
        form: &ToolForm,
        merged: bool,
    ) -> Result<(Option<Self>, bool)> {
        let mut names = BTreeMap::new();
        for desc in entries {
            let name = desc["name"].as_str().context("missing tool name")?;
            ensure!(names.insert(name, desc).is_none(), "duplicate tool name");
        }
        names.retain(|name, desc| filter.includes(name, desc));
        let root = self.server_root(server);
        let has_alias = merged && root != ROOT;
        let directory = self.node(root).unwrap().child("tools");
        let mut visibility = Vec::new();
        let mut changed = false;
        if let Some(dir) = directory {
            for (_, ino) in &self.node(dir).unwrap().children {
                let node = self.node(*ino).unwrap();
                let Kind::Tool(tool) = &node.entry.kind else {
                    anyhow::bail!("unexpected entry in tools directory");
                };
                let desc = names.remove(tool.name.as_ref());
                if let Some(desc) = desc {
                    let digest = tool_definition(desc)?;
                    changed |= node.entry.attrs[TOOL_DEFINITION] != digest.as_bytes();
                }
                if self.visible(*ino) != desc.is_some() {
                    // A withdrawn tool has zero links but keeps its inode and reserved names.
                    let links = if desc.is_some() {
                        1 + u32::from(has_alias)
                    } else {
                        0
                    };
                    visibility.push((*ino, links));
                }
            }
        }
        if names.is_empty() && visibility.is_empty() {
            return Ok((None, changed));
        }
        let mut paths = template.for_replay();
        let attempt = paths.reservation();
        let update = || -> Result<Self> {
            for (name, desc) in names {
                let count = paths.paths.len();
                paths.add_tool(name, desc, form, filter)?;
                ensure!(paths.paths.len() > count, "conflicting tool path");
            }
            let mut next = self.clone();
            next.bytes = paths.bytes;
            for (ino, links) in visibility {
                next.nodes[(ino - ROOT) as usize].nlink = links;
            }
            if !paths.paths.is_empty() {
                let dir = match directory {
                    Some(dir) => dir,
                    None => next.add_node(root, "tools".into(), Entry::default())?,
                };
                let alias = if has_alias {
                    Some(match next.nodes[0].child("tools") {
                        Some(dir) => dir,
                        None => next.add_node(ROOT, "tools".into(), Entry::default())?,
                    })
                } else {
                    None
                };
                let mut held: BTreeSet<_> = alias
                    .into_iter()
                    .flat_map(|parent| &next.node(parent).unwrap().children)
                    .map(|(name, _)| name.clone())
                    .collect();
                for (mut path, id) in paths.paths {
                    let name = path.pop().expect("tool paths have a filename");
                    ensure!(
                        directory.is_none_or(|dir| self.node(dir).unwrap().child(&name).is_none()),
                        "conflicting tool path"
                    );
                    let entry = std::mem::take(&mut paths.entries[id]);
                    let ino = next.add_node(dir, name.clone(), entry)?;
                    next.nodes[(ino - ROOT) as usize].server = server;
                    if let Some(parent) = alias {
                        let alias = if held.contains(&name) {
                            qualified_alias(&next.labels[server], &name)
                        } else {
                            name
                        };
                        ensure!(held.insert(alias.clone()), "conflicting tool alias");
                        next.link_entry(parent, alias, ino)?;
                    }
                }
            }
            if let (
                Some(ino),
                ToolForm::Bash {
                    helper,
                    interpreter,
                },
            ) = (next.nodes[0].child("search"), form)
            {
                let executable = next.search_executable(helper, interpreter)?;
                next.nodes[(ino - ROOT) as usize].entry.kind = Kind::Search(executable);
            }
            Ok(next)
        };
        match update() {
            Ok(next) => Ok((Some(next), changed)),
            Err(error) => {
                attempt.release();
                Err(error)
            }
        }
    }

    /// Add the catalog a failed server has now discovered below its directory. Every inode of
    /// this tree keeps its number and the new nodes number on from the last one. A name that
    /// `tools`, `resources` or `skills` already hold stays with its owner, and the newcomer is
    /// published as `label:name`, where a fresh merge would prefix both.
    pub(crate) fn graft(&self, server: usize, source: Tree, tools: &ToolForm) -> Result<Self> {
        self.grafted(server, source, Some(tools))
    }

    /// Add the catalog below the server's directory only. The merged namespaces and `search`
    /// stay as they are, for a mount that has not yet settled every server's first outcome.
    pub(crate) fn graft_qualified(&self, server: usize, source: Tree) -> Result<Self> {
        self.grafted(server, source, None)
    }

    fn grafted(&self, server: usize, source: Tree, tools: Option<&ToolForm>) -> Result<Self> {
        let mut tree = self.clone();
        // The attempt that built `source` pays for what the graft adds, so a failure refunds it.
        tree.bytes = source.bytes.clone();
        let root = tree.server_root(server);
        let base = tree.nodes.len() as u64;
        let renumber = |ino: u64| if ino == ROOT { root } else { base + ino - 1 };
        for (index, mut node) in source.nodes.into_iter().enumerate() {
            for (_, child) in &mut node.children {
                *child = renumber(*child);
            }
            if index == 0 {
                let directory = &mut tree.nodes[(root - ROOT) as usize];
                directory.nlink += node.nlink - 2;
                directory.children.extend(node.children);
                continue;
            }
            node.parent = renumber(node.parent);
            node.server = server;
            tree.nodes.push(node);
        }
        if tools.is_some() && !tree.roots.is_empty() {
            let label = tree.labels[server].clone();
            for namespace in NAMESPACES {
                let Some(origin) = tree.nodes[(root - ROOT) as usize].child(namespace) else {
                    continue;
                };
                let alias = match tree.nodes[0].child(namespace) {
                    Some(alias) => alias,
                    None => tree.add_node(ROOT, namespace.into(), Entry::default())?,
                };
                tree.alias_into(alias, origin, namespace, &label)?;
            }
        }
        // Readers hold offsets into the listings that were mounted, so those only grow at the
        // end. A directory the graft made has no reader yet.
        for node in &mut tree.nodes[self.nodes.len()..] {
            node.sort_children();
        }
        if let (
            Some(search),
            Some(ToolForm::Bash {
                helper,
                interpreter,
            }),
        ) = (tree.nodes[0].child("search"), tools)
        {
            let executable = tree.search_executable(helper, interpreter)?;
            tree.nodes[(search - ROOT) as usize].entry.kind = Kind::Search(executable);
        }
        Ok(tree)
    }

    /// The tree with the merged namespaces and the `search` script that a complete merge has.
    /// Every inode and every listing keeps its place: the nodes this adds follow the last one.
    pub(crate) fn aliased(&self, tools: &ToolForm) -> Result<Self> {
        let mut tree = self.clone();
        // This attempt pays for what it adds, so a failure refunds it.
        let attempt = self.bytes.child();
        tree.bytes = attempt.clone();
        let built = tree.alias_namespaces().and_then(|()| {
            for node in &mut tree.nodes[self.nodes.len()..] {
                node.sort_children();
            }
            match tools {
                ToolForm::Bash {
                    helper,
                    interpreter,
                } => tree.add_search(helper, interpreter),
                ToolForm::Executable(_) => Ok(()),
            }
        });
        if let Err(error) = built {
            attempt.refund();
            return Err(error);
        }
        Ok(tree)
    }

    /// Publish the children of `origin` under a directory that other servers may share.
    fn alias_into(&mut self, parent: u64, origin: u64, namespace: &str, label: &str) -> Result<()> {
        let mut pending = vec![(parent, origin)];
        while let Some((parent, origin)) = pending.pop() {
            let held: BTreeMap<String, u64> = self.nodes[(parent - ROOT) as usize]
                .children
                .iter()
                .cloned()
                .collect();
            for (name, ino) in self.nodes[(origin - ROOT) as usize].children.clone() {
                match held.get(&name) {
                    None => self.alias_origin(parent, name, ino)?,
                    Some(&owner)
                        if self.mergeable(owner, namespace) && self.mergeable(ino, namespace) =>
                    {
                        pending.push((owner, ino));
                    }
                    Some(_) => {
                        let prefixed = qualified_alias(label, &name);
                        ensure!(
                            self.nodes[(parent - ROOT) as usize]
                                .child(&prefixed)
                                .is_none(),
                            "conflicting catalog name: {prefixed}"
                        );
                        self.alias_origin(parent, prefixed, ino)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// A directory that no file claims as its own can hold the children of several servers.
    fn mergeable(&self, ino: u64, namespace: &str) -> bool {
        let node = &self.nodes[(ino - ROOT) as usize];
        node.is_directory()
            && !node.entry.attrs.contains_key(URI)
            && !(namespace == "skills" && node.child("SKILL.md").is_some())
    }

    /// Link one server's file, or copy its directory with everything below it, into `parent`.
    fn alias_origin(&mut self, parent: u64, name: String, origin: u64) -> Result<()> {
        let mut pending = Vec::new();
        self.add_alias(parent, name, &[origin], &mut pending)?;
        while let Some((parent, origins)) = pending.pop() {
            for origin in origins {
                for (name, ino) in self.nodes[(origin - ROOT) as usize].children.clone() {
                    self.add_alias(parent, name, &[ino], &mut pending)?;
                }
            }
        }
        Ok(())
    }

    /// The `search` script of this catalog. Its bytes are charged to a ledger that the script
    /// itself holds, so the charge goes back to the pool when the last tree, view or open handle
    /// that keeps the script lets go of it, and a replaced script is not counted beside its
    /// replacement.
    fn search_executable(&self, helper: &Path, interpreter: &Path) -> Result<Executable> {
        let charge = self.bytes.scoped();
        let script = crate::search::script(helper, interpreter, self, &charge)?;
        Ok(Executable::search(script, charge))
    }

    fn add_search(&mut self, executable: &Path, interpreter: &Path) -> Result<()> {
        let search = self.search_executable(executable, interpreter)?;
        self.bytes.charge(b"text/x-shellscript".len())?;
        self.add_node(
            ROOT,
            "search".into(),
            Entry {
                kind: Kind::Search(search),
                attrs: BTreeMap::from([(MIME, b"text/x-shellscript".to_vec())]),
                ..Entry::default()
            },
        )?;
        Ok(())
    }
}

#[cfg(test)]
impl Default for Paths {
    fn default() -> Self {
        Self::for_mount(1, false).unwrap().pop().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_reservation_keeps_the_larger_of_old_and_new_in_each_limit_until_it_commits() {
        let mount = Paths::for_mount(2, false).unwrap();
        mount[0].leave(20, 20);
        mount[0].reserve_growth(15, 15).unwrap().commit();

        // Bytes shrink while nodes grow.
        let changing = mount[0].reserve_growth(5, 18).unwrap();
        // 15 bytes and 18 nodes are still held: 5 and 2 are left.
        assert!(mount[1].reserve_growth(6, 1).is_err());
        assert!(mount[1].reserve_growth(1, 3).is_err());
        drop(changing);

        // Nodes shrink while bytes grow. Neither can be spent before commit.
        let changing = mount[0].reserve_growth(18, 5).unwrap();
        assert!(mount[1].reserve_growth(1, 6).is_err());
        assert!(mount[1].reserve_growth(3, 1).is_err());
        drop(changing);

        // The old entry is back, not the intermediate one: exactly 5 and 5 are left.
        assert_eq!(mount[0].taken(), Some((15, 15)));
        assert!(mount[1].reserve_growth(6, 5).is_err());
        assert!(mount[1].reserve_growth(5, 6).is_err());
        mount[1].reserve_growth(5, 5).unwrap().commit();

        // Committing is what lowers it.
        mount[0].reserve_growth(5, 15).unwrap().commit();
        assert_eq!(mount[0].taken(), Some((5, 15)));
    }

    #[test]
    fn the_shared_launcher_image_charge_survives_a_failed_first_server() {
        let image = ToolForm::Executable(Arc::from(vec![0u8; 4096]));
        let paths =
            Paths::for_mount_options(2, ["a", "b"].into_iter(), NamingPolicy::Windows, &image)
                .unwrap();
        let after_charge = paths[1].bytes.remaining();
        paths[0].bytes.refund();
        assert_eq!(paths[1].bytes.remaining(), after_charge);
    }

    #[test]
    fn a_restarted_collector_starts_with_the_mounts_budgets_not_what_the_mount_spent() {
        let image = ToolForm::Executable(Arc::from(vec![0u8; 4096]));
        let mount = || {
            Paths::for_mount_options(1, ["a"].into_iter(), NamingPolicy::Windows, &image)
                .unwrap()
                .pop()
                .unwrap()
        };
        let untouched = mount();
        let spent = mount();
        spent.bytes.charge(1000).unwrap();
        *spent.remaining.lock().unwrap() -= 5;

        let restarted = spent.restarted().unwrap();
        assert_eq!(restarted.bytes.remaining(), untouched.bytes.remaining());
        assert_eq!(
            *restarted.remaining.lock().unwrap(),
            *untouched.remaining.lock().unwrap()
        );
        assert_eq!(restarted.windows_prefix, untouched.windows_prefix);
        assert!(spent.bytes.remaining() < restarted.bytes.remaining());
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn posix_catalog_keeps_the_upstream_entry_and_node_cost() {
        assert_eq!(size_of::<Entry>(), 96);
        assert_eq!(size_of::<Node>(), 144);
        let mut paths = Paths::default();
        let description = "x".repeat(1604);
        for i in 0..10_000 {
            let name = format!("{i:05}");
            let uri = format!("test://catalog/{name}");
            let desc = json!({"description":description, "name":name});
            add_resource(&mut paths, &uri, Entry::resource(&uri, &desc)).unwrap();
        }
        let mut tree = Tree::build(paths).unwrap();
        tree.finish(&ToolForm::bash("oxmcp-tool")).unwrap();
    }

    #[test]
    fn paths_are_unique_and_confined() {
        assert_eq!(uri_path("foo://a/b/c"), ["foo", "a", "b", "c"]);
        let uris = [
            "x://a/b",
            "x:a/b",
            "x:///a/b",
            "x://a//b",
            "x://a/b/",
            "x://a/b?q/a",
            "x://a/b%3Fq/a",
            "x://a/b#q/a",
            "x://a/../b",
            "x://a/%2E%2E/b",
            "x://a/~empty/b",
            "x://a/雪",
            "raw",
            "x://a/./b",
        ];
        let paths: BTreeSet<_> = uris.iter().map(|s| uri_path(s)).collect();
        assert_eq!(paths.len(), uris.len());
        for p in paths.into_iter().flatten() {
            assert!(!["", ".", ".."].contains(&p.as_str()) && !p.contains('/'));
        }
        assert!(component(&"x".repeat(300)).len() <= 255);
        assert!(uri_path(&format!("x://{}", "abc/".repeat(1500))).len() <= 2);
        assert_eq!(component("a/b"), "a%2Fb");
    }

    #[test]
    fn prefix_collisions_keep_both_files() {
        let mut paths = Paths::default();
        for u in ["foo://a/b/c", "foo://a/b", "foo://a/b/~value"] {
            add_resource(&mut paths, u, Entry::resource(u, &json!({}))).unwrap();
        }
        let tree = Tree::build(paths).unwrap();
        let mut n = tree.node(ROOT).unwrap();
        for segment in ["resources", "foo", "a", "b"] {
            n = tree.node(n.child(segment).unwrap()).unwrap();
        }
        assert_eq!(
            n.children
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["%7Evalue", "c", "~value"]
        );
    }

    #[test]
    fn bounded_names_preserve_the_encoded_component_and_original_uri_hashes() {
        let name = "á.".repeat(90);
        let encoded = "%C3%A1.".repeat(90);
        assert_eq!(
            component(&name),
            format!("~sha256-{:x}", Sha256::digest(encoded.as_bytes()))
        );
        let uri = format!("docs://library/{}?revision=one", "section/".repeat(390));
        assert_eq!(
            uri_path(&uri),
            [
                "docs".to_owned(),
                format!("~uri-{:x}", Sha256::digest(uri.as_bytes()))
            ]
        );
    }

    #[test]
    fn generated_tool_and_search_script_draw_from_the_catalog_budget() {
        let mut paths = Paths::default();
        let budget = paths.bytes.clone();
        let helper = Path::new("oxmcp-tool");
        let interpreter = Path::new("/nix/store/example-bash/bin/bash");
        let name = "lookup";
        let desc = json!({"inputSchema": {"type": "object"}, "description": "Find a record"});
        let form = ToolForm::Bash {
            helper: helper.into(),
            interpreter: interpreter.into(),
        };
        let shebang = b"#!/nix/store/example-bash/bin/bash\n";
        let helper_bytes =
            crate::tool::quoted_len(helper.as_os_str().as_encoded_bytes(), 32).unwrap();
        let short = Paths {
            bytes: CatalogBudget::with_limit(
                crate::tool::TOOL_SCRIPT.len() + helper_bytes + shebang.len() - 1,
            ),
            ..Paths::default()
        };
        assert!(
            short
                .tool_entry(name, &desc, &form, name, &ToolFilter::default())
                .is_err()
        );
        let entry = paths
            .tool_entry(name, &desc, &form, name, &ToolFilter::default())
            .unwrap();
        let Kind::Tool(tool) = &entry.kind else {
            unreachable!()
        };
        assert!(tool.executable.image.starts_with(shebang));
        let tool_bytes =
            tool.executable.image.len() + entry.attrs.values().map(Vec::len).sum::<usize>();
        let before = budget.remaining();
        paths
            .insert(vec!["tools".into(), name.into()], entry)
            .unwrap();
        assert!(before - budget.remaining() >= tool_bytes);

        let tree = Tree::build(paths).unwrap();
        let expected =
            crate::search::script(helper, interpreter, &tree, &CatalogBudget::default()).unwrap();
        assert!(expected.starts_with(shebang));
        // Leave the actual mount budget one byte short of its generated index.
        budget
            .charge(budget.remaining() - (expected.len() - 1))
            .unwrap();
        assert!(crate::search::script(helper, interpreter, &tree, &tree.bytes).is_err());
        let exact = CatalogBudget::with_limit(expected.len());
        assert_eq!(
            crate::search::script(helper, interpreter, &tree, &exact).unwrap(),
            expected
        );
        assert_eq!(exact.remaining(), 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn script_helper_selects_the_direct_helper_shebang_and_keeps_fallback_metadata() {
        let desc = json!({"inputSchema": {"type": "object"}, "description": "Find a record"});
        for (mode, first) in [
            (ScriptMode::Native, &b"#!/opt/oxmcp-tool script\n"[..]),
            (ScriptMode::Shared, &b"#!/opt/oxmcp-tool script\n"[..]),
            (ScriptMode::Bash, &b"#!/bin/bash\n"[..]),
        ] {
            let form = ToolForm::Bash {
                helper: "/opt/oxmcp-tool".into(),
                interpreter: "/bin/bash".into(),
            };
            let entry = Paths {
                mode,
                ..Paths::default()
            }
            .tool_entry(
                "lookup",
                &desc,
                &form,
                "lookup",
                &ToolFilter {
                    read_only: true,
                    ..ToolFilter::default()
                },
            )
            .unwrap();
            assert_eq!(
                entry.attrs[TOOL_DEFINITION],
                tool_definition(&desc).unwrap().as_bytes()
            );
            let Kind::Tool(tool) = &entry.kind else {
                unreachable!()
            };
            assert!(tool.executable.image.starts_with(first));
            let parsed = crate::tool::parse_script(&tool.executable.image).unwrap();
            assert_eq!(parsed.input_schema, Some(desc["inputSchema"].clone()));
        }
    }

    fn inode_at(tree: &Tree, path: &str) -> u64 {
        path.split('/').fold(ROOT, |ino, part| {
            tree.node(ino).unwrap().child(part).unwrap()
        })
    }

    #[test]
    fn native_skill_file_keeps_one_inode_across_prefix_relocation() {
        let mut paths = Paths::default();
        let dir = "repo://manual";
        let file = "repo://manual/SKILL.md";
        let child = "repo://manual/SKILL.md/revision";
        let directory = Entry::resource(dir, &json!({"mimeType": "inode/directory"}));
        add_skill_file(&mut paths, dir, directory, None).unwrap();
        // The ordinary catalog has a child below the file. The skill view
        // has no such child, so only the ordinary path moves under ~value.
        add_resource(&mut paths, file, Entry::resource(file, &Value::Null)).unwrap();
        add_resource(&mut paths, child, Entry::resource(child, &Value::Null)).unwrap();
        add_skill_file(
            &mut paths,
            file,
            Entry::resource(file, &json!({"size": 42})),
            None,
        )
        .unwrap();
        let mut tree = Tree::build(paths).unwrap();
        let resource_path = "resources/repo/manual/SKILL.md/~value";
        let skill_path = "skills/~scheme/repo/manual/SKILL.md";
        let ino = inode_at(&tree, resource_path);
        assert_eq!(ino, inode_at(&tree, skill_path));
        assert_eq!(tree.node(ino).unwrap().nlink, 2);
        assert_eq!(tree.node(ino).unwrap().entry.size, 42);
        let dir1 = inode_at(&tree, "resources/repo/manual");
        let dir2 = inode_at(&tree, "skills/~scheme/repo/manual");
        assert_ne!(dir1, dir2);
        assert_ne!(
            tree.node(dir1).unwrap().parent,
            tree.node(dir2).unwrap().parent
        );

        tree.finish(&ToolForm::bash("oxmcp-tool")).unwrap();
        let Kind::Search(index) = &tree.node(inode_at(&tree, "search")).unwrap().entry.kind else {
            unreachable!()
        };
        let index = std::str::from_utf8(&index.image).unwrap();
        for path in [resource_path, skill_path] {
            assert!(index.contains(&format!("#[\"{path}\",")));
        }
    }

    #[test]
    fn native_skill_projections_reserve_once_per_distinct_path() {
        let uri = "repo://manual/SKILL.md";
        // Root and search, then resources/repo/manual/SKILL.md (5) and
        // skills/~scheme/repo/manual/SKILL.md (6), including prefix reserves.
        for (limit, fits) in [(12, false), (13, true)] {
            let mut paths = Paths::with_limit(1, false, limit).unwrap().pop().unwrap();
            let result = add_skill_file(&mut paths, uri, Entry::resource(uri, &json!({})), None);
            assert_eq!(result.is_ok(), fits);
            if fits {
                let updated = Entry::resource(uri, &json!({"size": 42}));
                add_skill_file(&mut paths, uri, updated, None).unwrap();
                assert_eq!(paths.paths.len(), 2);
                assert_eq!(paths.entries.len(), 1);
                assert_eq!(paths.entries[0].size, 42);
                assert_eq!(*paths.remaining.lock().unwrap(), 0);
            }
        }
    }

    #[test]
    fn concurrent_server_catalogs_draw_from_one_mount_limit() {
        // Two backend roots, a mount root, search, and room for just one
        // two-component path in both the server-specific and merged views.
        assert!(Paths::with_limit(2, true, 3).is_err());
        let servers = Paths::with_limit(2, true, 4 + 2 * (2 + 1)).unwrap();
        std::thread::scope(|scope| {
            let workers: Vec<_> = servers
                .into_iter()
                .map(|mut paths| {
                    scope.spawn(move || {
                        paths.insert(vec!["tools".into(), "read".into()], Entry::default())
                    })
                })
                .collect();
            let accepted = workers
                .into_iter()
                .map(|w| w.join().unwrap())
                .filter(Result::is_ok)
                .count();
            assert_eq!(accepted, 1);
        });
    }

    #[test]
    fn reservations_cover_prefix_files_collisions_and_all_named_links() {
        // The two plain resource paths reserve 8 + 10 units per server. The
        // skill and resource views of the skill file reserve a further 8 + 10.
        let limit = 4 + 2 * (8 + 10 + 8 + 10);
        let servers = Paths::with_limit(2, true, limit).unwrap();
        let mut trees = Vec::new();
        for (mut paths, name) in servers.into_iter().zip(["alpha", "tools"]) {
            for uri in [
                "notes://shared",
                "notes://shared/guide",
                "skill://guide/SKILL.md",
            ] {
                add_resource(&mut paths, uri, Entry::resource(uri, &json!({}))).unwrap();
            }
            trees.push((name.into(), Tree::build(paths).unwrap()));
        }
        let mut tree = Tree::merge(trees).unwrap();
        tree.finish(&ToolForm::bash("oxmcp-tool")).unwrap();
        let occurrences = 1 + tree
            .nodes
            .iter()
            .map(|node| node.children.len())
            .sum::<usize>();
        assert!(occurrences > tree.nodes.len()); // Hard links are charged as well.
        assert!(occurrences <= limit);
        let lookup = |path| inode_at(&tree, path);
        assert_eq!(
            lookup("resources/notes/shared/alpha:~value"),
            lookup("alpha/resources/notes/shared/~value")
        );
        assert_eq!(
            lookup("skills/tools:guide/SKILL.md"),
            lookup("~server-tools/skills/guide/SKILL.md")
        );
        let alpha = lookup("alpha/skills/guide/SKILL.md");
        let other = lookup("~server-tools/skills/guide/SKILL.md");
        assert_eq!(alpha, lookup("alpha/resources/skill/guide/SKILL.md"));
        assert_eq!(
            other,
            lookup("~server-tools/resources/skill/guide/SKILL.md")
        );
        assert_ne!(alpha, other);
        // Both server paths plus the merged resources and skills links.
        assert_eq!(tree.node(alpha).unwrap().nlink, 4);
        assert_eq!(tree.node(other).unwrap().nlink, 4);
        assert!(tree.node(lookup("search")).is_some());
    }

    fn catalog(paths: &mut Paths, tools: &[&str], uris: &[&str]) {
        let form = ToolForm::bash("oxmcp-tool");
        let desc = json!({"inputSchema": {"type": "object"}, "description": "a tool"});
        for tool in tools {
            paths
                .add_tool(tool, &desc, &form, &ToolFilter::default())
                .unwrap();
        }
        for uri in uris {
            add_resource(paths, uri, Entry::resource(uri, &json!({}))).unwrap();
        }
    }

    type Found<'a> = Option<(&'a [&'a str], &'a [&'a str])>;

    fn mounted(servers: [(&str, Found); 3]) -> Tree {
        let paths = Paths::for_mount(3, true).unwrap();
        let trees = servers
            .into_iter()
            .zip(paths)
            .map(|((name, found), mut paths)| {
                if let Some((tools, uris)) = found {
                    catalog(&mut paths, tools, uris);
                }
                (name.to_owned(), Tree::build(paths).unwrap())
            })
            .collect();
        let mut tree = Tree::merge(trees).unwrap();
        tree.add_status().unwrap();
        tree.finish(&ToolForm::bash("oxmcp-tool")).unwrap();
        tree
    }

    fn discovered(tools: &[&str], uris: &[&str]) -> Tree {
        let mut paths = Paths::for_mount(3, true).unwrap().remove(1);
        catalog(&mut paths, tools, uris);
        Tree::build(paths).unwrap()
    }

    #[test]
    fn a_grafted_server_keeps_every_inode_and_never_renames_a_name_already_taken() {
        let old = mounted([
            (
                "a",
                Some((&["read"], &["notes://shared/guide", "notes://a/only"])),
            ),
            ("b", None),
            ("c", Some((&["list"], &["notes://c/only"]))),
        ]);
        let tools = ToolForm::bash("oxmcp-tool");
        let new = old
            .graft(
                1,
                discovered(
                    &["read", "write"],
                    &[
                        "notes://shared/guide",
                        "notes://shared/other",
                        "notes://b/only",
                    ],
                ),
                &tools,
            )
            .unwrap();
        for (ino, node) in old.nodes.iter().enumerate() {
            let kept = new.node(ino as u64 + ROOT).unwrap();
            assert_eq!(kept.parent, node.parent, "inode {ino}");
            for (name, child) in &node.children {
                assert_eq!(kept.child(name), Some(*child), "{name} in inode {ino}");
            }
        }
        let lookup = |path| inode_at(&new, path);
        assert_eq!(lookup("b"), inode_at(&old, "b"));
        assert_eq!(lookup("status"), inode_at(&old, "status"));
        assert_eq!(lookup("search"), inode_at(&old, "search"));
        // A name another server holds stays with it; the newcomer carries its server's prefix.
        assert_eq!(lookup("tools/read"), inode_at(&old, "tools/read"));
        assert_eq!(lookup("tools/b:read"), lookup("b/tools/read"));
        assert_ne!(lookup("tools/b:read"), lookup("tools/read"));
        assert_eq!(lookup("tools/write"), lookup("b/tools/write"));
        assert_eq!(lookup("tools/list"), inode_at(&old, "tools/list"));
        assert_eq!(
            lookup("resources/notes/shared/guide"),
            inode_at(&old, "resources/notes/shared/guide")
        );
        assert_eq!(
            lookup("resources/notes/shared/b:guide"),
            lookup("b/resources/notes/shared/guide")
        );
        assert_eq!(
            lookup("resources/notes/shared/other"),
            lookup("b/resources/notes/shared/other")
        );
        assert_eq!(
            lookup("resources/notes/b/only"),
            lookup("b/resources/notes/b/only")
        );
        // A client that is part-way through a listing holds an offset into it: what was listed
        // stays where it was, the new names follow, and every name is still found by lookup.
        let mut appended = 0;
        for (ino, node) in old.nodes.iter().enumerate() {
            let grown = new.node(ino as u64 + ROOT).unwrap();
            assert_eq!(
                grown.children[..node.children.len()],
                node.children[..],
                "inode {ino}"
            );
            appended += grown.children.len() - node.children.len();
        }
        assert!(appended > 0);
        for (ino, node) in new.nodes.iter().enumerate() {
            for (name, child) in &node.children {
                assert_eq!(node.child(name), Some(*child), "{name} in inode {ino}");
            }
            assert_eq!(node.child("~absent"), None, "inode {ino}");
        }
        let subdirectories = |tree: &Tree, ino| {
            tree.node(ino)
                .unwrap()
                .children
                .iter()
                .filter(|(_, child)| tree.node(*child).unwrap().is_directory())
                .count() as u32
        };
        for ino in 1..=new.nodes.len() as u64 {
            if new.node(ino).unwrap().is_directory() {
                assert_eq!(
                    new.node(ino).unwrap().nlink,
                    2 + subdirectories(&new, ino),
                    "{ino}"
                );
            }
        }
        let search = match &new.node(lookup("search")).unwrap().entry.kind {
            Kind::Search(executable) => String::from_utf8(executable.image.to_vec()).unwrap(),
            _ => panic!("search is a script"),
        };
        assert!(search.contains("tools/b:read") && search.contains("tools/write"));
    }

    #[test]
    fn a_hidden_alias_stays_with_its_server_and_its_definition() {
        let mut paths = Paths::for_mount(3, true).unwrap();
        let form = ToolForm::bash("oxmcp-tool");
        let filter = ToolFilter::default();
        let read = json!({"name": "read", "inputSchema": {"type": "object"}});
        paths[0].add_tool("read", &read, &form, &filter).unwrap();
        let templates: Vec<_> = paths.iter().map(Paths::for_replay).collect();
        let qualified = Tree::import(
            ["a", "b", "c"]
                .into_iter()
                .zip(paths)
                .map(|(label, paths)| (label.to_owned(), Tree::build(paths).unwrap()))
                .collect(),
        )
        .unwrap();
        let original = qualified.aliased(&form).unwrap();
        // A removal can precede publication of the merged paths.
        let withdrawn = qualified
            .refresh_tools(0, std::iter::empty(), &filter, &templates[0], &form, false)
            .unwrap()
            .0
            .unwrap()
            .aliased(&form)
            .unwrap();
        let reserved = inode_at(&withdrawn, "tools");
        assert_eq!(
            withdrawn.child(withdrawn.node(reserved).unwrap(), "read"),
            None
        );
        let update = |tree: &Tree, server: usize, tools: &[Value]| {
            tree.refresh_tools(
                server,
                tools.iter(),
                &filter,
                &templates[server],
                &form,
                true,
            )
        };
        let old = inode_at(&original, "tools/read");
        let dir = inode_at(&original, "tools");
        let hidden = update(&original, 0, &[]).unwrap().0.unwrap();
        assert_eq!(hidden.node(old).unwrap().nlink, 0);
        assert_eq!(original.node(old).unwrap().nlink, 2);
        let other = update(&hidden, 1, std::slice::from_ref(&read))
            .unwrap()
            .0
            .unwrap();
        assert_eq!(other.child(other.node(dir).unwrap(), "read"), None);
        assert_eq!(
            inode_at(&other, "tools/b:read"),
            inode_at(&other, "b/tools/read")
        );
        assert!(update(&other, 0, &[read.clone(), read.clone()]).is_err());
        let old_digest = &original.node(old).unwrap().entry.attrs[TOOL_DEFINITION];
        let mut changed = read;
        changed["description"] = json!("different");
        let (restored, needs_remount) = update(&other, 0, &[changed]).unwrap();
        let restored = restored.unwrap();
        assert!(needs_remount);
        assert_eq!(restored.node(old).unwrap().nlink, 2);
        assert_eq!(
            restored.child(restored.node(dir).unwrap(), "read"),
            Some(old)
        );
        assert_eq!(
            &restored.node(old).unwrap().entry.attrs[TOOL_DEFINITION],
            old_digest
        );
    }

    #[test]
    fn a_grafted_namespace_that_no_server_had_is_created_once() {
        let old = mounted([("a", None), ("b", None), ("c", None)]);
        assert!(old.node(ROOT).unwrap().child("tools").is_none());
        let new = old
            .graft(1, discovered(&["read"], &[]), &ToolForm::bash("oxmcp-tool"))
            .unwrap();
        assert_eq!(inode_at(&new, "tools/read"), inode_at(&new, "b/tools/read"));
        assert_eq!(
            new.node(ROOT).unwrap().nlink,
            old.node(ROOT).unwrap().nlink + 1
        );
    }

    // The server path of the inode behind every file of the merged namespaces.
    fn merged_files(tree: &Tree) -> BTreeMap<String, String> {
        let walk = |start: &str| {
            let mut files = Vec::new();
            let mut stack = vec![(inode_at(tree, start), start.to_owned())];
            while let Some((dir, path)) = stack.pop() {
                for (name, ino) in &tree.node(dir).unwrap().children {
                    let path = format!("{path}/{name}");
                    if tree.node(*ino).unwrap().is_directory() {
                        stack.push((*ino, path));
                    } else {
                        files.push((path, *ino));
                    }
                }
            }
            files
        };
        let servers: BTreeMap<u64, String> = ["a", "b", "c"]
            .into_iter()
            .flat_map(walk)
            .map(|(path, ino)| (ino, path))
            .collect();
        NAMESPACES
            .into_iter()
            .filter(|namespace| tree.node(ROOT).unwrap().child(namespace).is_some())
            .flat_map(walk)
            .map(|(path, ino)| (path, servers[&ino].clone()))
            .collect()
    }

    #[test]
    fn merged_namespaces_added_after_qualified_grafts_match_a_complete_merge() {
        let tools = ToolForm::bash("oxmcp-tool");
        let catalogs: [(&[&str], &[&str]); 3] = [
            (&["read"], &["notes://shared/guide", "notes://a/only"]),
            (
                &["read", "write"],
                &["notes://shared/guide", "notes://b/only"],
            ),
            (&["list", "write"], &["notes://c/only"]),
        ];
        let found = |index: usize| {
            let mut paths = Paths::for_mount(3, true).unwrap().remove(index);
            catalog(&mut paths, catalogs[index].0, catalogs[index].1);
            Tree::build(paths).unwrap()
        };
        let complete = mounted([
            ("a", Some(catalogs[0])),
            ("b", Some(catalogs[1])),
            ("c", Some(catalogs[2])),
        ]);
        let expected = merged_files(&complete);
        assert_eq!(expected["tools/a:read"], "a/tools/read");
        assert_eq!(expected["tools/b:read"], "b/tools/read");
        assert_eq!(expected["tools/b:write"], "b/tools/write");
        assert_eq!(expected["tools/c:write"], "c/tools/write");
        assert_eq!(expected["tools/list"], "c/tools/list");
        for order in [[1, 2], [2, 1]] {
            let empty = || Tree::empty(CatalogBudget::default(), NamingPolicy::Posix).unwrap();
            let mut tree = Tree::import(vec![
                ("a".into(), found(0)),
                ("b".into(), empty()),
                ("c".into(), empty()),
            ])
            .unwrap();
            tree.add_status().unwrap();
            for server in order {
                tree = tree.graft_qualified(server, found(server)).unwrap();
            }
            let root = tree.node(ROOT).unwrap();
            assert_eq!(
                root.children
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
                ["a", "b", "c", "status"]
            );
            let merged = tree.aliased(&tools).unwrap();
            assert_eq!(merged_files(&merged), expected, "{order:?}");
            for (ino, node) in tree.nodes.iter().enumerate() {
                let kept = merged.node(ino as u64 + ROOT).unwrap();
                assert_eq!(kept.children[..node.children.len()], node.children[..]);
            }
            assert_eq!(
                inode_at(&merged, "b/tools/write"),
                inode_at(&tree, "b/tools/write")
            );
            let search = match &merged.node(inode_at(&merged, "search")).unwrap().entry.kind {
                Kind::Search(executable) => String::from_utf8(executable.image.to_vec()).unwrap(),
                _ => panic!("search is a script"),
            };
            assert!(search.contains("tools/b:write") && search.contains("tools/list"));
        }
    }

    #[test]
    fn a_single_unnamed_server_grows_below_the_mount_root() {
        let tools = ToolForm::bash("oxmcp-tool");
        let mut old = Tree::empty(CatalogBudget::default(), NamingPolicy::Posix).unwrap();
        old.add_status().unwrap();
        old.finish(&tools).unwrap();
        let mut paths = Paths::for_mount(1, false).unwrap().remove(0);
        catalog(&mut paths, &["read"], &["notes://a/only"]);
        let new = old.graft(0, Tree::build(paths).unwrap(), &tools).unwrap();
        let names: Vec<_> = new
            .node(ROOT)
            .unwrap()
            .children
            .iter()
            .map(|(n, _)| n.as_str())
            .collect();
        assert_eq!(names, ["search", "status", "resources", "tools"]);
        let root = new.node(ROOT).unwrap();
        for (name, ino) in &root.children {
            assert_eq!(root.child(name), Some(*ino), "{name}");
        }
        assert_eq!(inode_at(&new, "status"), inode_at(&old, "status"));
        assert_eq!(inode_at(&new, "search"), inode_at(&old, "search"));
        assert_eq!(new.node(ROOT).unwrap().nlink, 4);
    }

    #[test]
    fn what_a_graft_adds_is_charged_to_the_attempt_that_found_the_catalog() {
        let old = mounted([("a", None), ("b", None), ("c", None)]);
        let source = discovered(&["read"], &["notes://b/only"]);
        let attempt = source.bytes.clone();
        let found = attempt.remaining();
        old.graft(1, source, &ToolForm::bash("oxmcp-tool")).unwrap();
        assert!(attempt.remaining() < found);
        attempt.refund();
        assert_eq!(attempt.remaining(), CatalogBudget::default().remaining());
    }

    // Mutation: charge the script to `self.bytes` instead of its own ledger in
    // `Tree::search_executable` -> the pool never gets back a script that was replaced, however many
    // views and readers have been dropped. Mutation: refund with the last tree instead of the last
    // holder of the bytes (`Executable::script` for the search script) -> the pool regains the script
    // while `reading` still holds it, and the exact checks below go RED.
    #[test]
    fn a_replaced_search_script_goes_back_to_the_pool_with_the_last_holder_of_its_bytes() {
        let tools = ToolForm::bash("oxmcp-tool");
        let mut paths = Paths::for_mount(3, true).unwrap();
        let mut second = paths[1].for_replay();
        let mut third = paths[2].for_replay();
        catalog(&mut second, &["read"], &["notes://b/only"]);
        catalog(&mut third, &["write"], &[]);
        let mut old = Tree::merge(
            ["a", "b", "c"]
                .into_iter()
                .zip(paths.drain(..))
                .map(|(name, paths)| (name.to_owned(), Tree::build(paths).unwrap()))
                .collect(),
        )
        .unwrap();
        old.add_status().unwrap();
        old.finish(&tools).unwrap();
        let pool = old.bytes.clone();
        let image = |tree: &Tree| match &tree.node(inode_at(tree, "search")).unwrap().entry.kind {
            Kind::Search(executable) => executable.image.clone(),
            _ => panic!("search is a script"),
        };
        let script = |tree: &Tree| image(tree).len();

        let reader = old.clone();
        // What an open handle keeps of the script after every tree is gone.
        let reading = image(&old);
        let first_script = reading.len();
        let new = old.graft(1, Tree::build(second).unwrap(), &tools).unwrap();
        let both = pool.remaining();
        drop(old);
        assert_eq!(pool.remaining(), both, "a reader still holds the old tree");
        drop(reader);
        assert_eq!(
            pool.remaining(),
            both,
            "a handle still holds the old script"
        );
        assert!(reading.starts_with(b"#!/bin/bash\n"));
        drop(reading);
        assert_eq!(pool.remaining(), both + first_script);

        let newer = new.graft(2, Tree::build(third).unwrap(), &tools).unwrap();
        let both = pool.remaining();
        let second_script = script(&new);
        drop(new);
        assert_eq!(pool.remaining(), both + second_script);
        let last = pool.remaining();
        let last_script = script(&newer);
        drop(newer);
        assert_eq!(pool.remaining(), last + last_script);
    }
}

#[cfg(test)]
mod windows_tests;
