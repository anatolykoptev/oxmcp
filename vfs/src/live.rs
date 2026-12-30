use std::time::{Duration, SystemTime};

use anyhow::Result;

use crate::tree::{Kind, Node, Tree};
use crate::{DirEntry, FileKind, FsError, InodeKind, ToolForm};

/// One immutable catalog. Everything a filesystem call answers comes from exactly one of these.
///
/// The fields are private to this module, so the rest of the crate reaches the tree only through
/// the methods below.
pub struct View {
    tree: Tree,
    number: u64,
    modified: SystemTime,
}

impl View {
    pub(crate) fn new(tree: Tree, modified: SystemTime) -> Self {
        Self {
            tree,
            number: 0,
            modified,
        }
    }

    /// The generation of this catalog: 0 for the one built at mount time.
    pub fn number(&self) -> u64 {
        self.number
    }

    /// When this catalog was built: the modification time of every directory and of `search`.
    pub(crate) fn modified(&self) -> SystemTime {
        self.modified
    }

    /// The next generation, with a failed server's discovered catalog below its directory. With
    /// no `tools` the merged namespaces and `search` are left out until `aliased`.
    pub(crate) fn grafted(
        &self,
        server: usize,
        source: Tree,
        tools: Option<&ToolForm>,
    ) -> Result<Self> {
        let tree = match tools {
            Some(tools) => self.tree.graft(server, source, tools)?,
            None => self.tree.graft_qualified(server, source)?,
        };
        Ok(self.next(tree))
    }

    /// The next generation, with the merged namespaces and `search` of a complete merge.
    pub(crate) fn aliased(&self, tools: &ToolForm) -> Result<Self> {
        Ok(self.next(self.tree.aliased(tools)?))
    }

    pub(crate) fn refresh_tools<'a>(
        &self,
        update: &crate::session::ToolUpdates,
        entries: impl Iterator<Item = &'a serde_json::Value>,
        merged: bool,
    ) -> Result<(Option<Self>, bool)> {
        let (tree, changed) = self.tree.refresh_tools(
            update.server,
            entries,
            &update.filter,
            &update.paths,
            &update.form,
            merged,
        )?;
        Ok((tree.map(|tree| self.next(tree)), changed))
    }

    fn next(&self, tree: Tree) -> Self {
        Self {
            tree,
            number: self.number + 1,
            modified: SystemTime::now().max(self.modified + Duration::from_nanos(1)),
        }
    }

    /// The directory inode of a server: the mount root unless the mount merges several servers.
    pub(crate) fn server_root(&self, server: usize) -> u64 {
        self.tree.server_root(server)
    }

    /// The one door from `lib.rs` to the tree, for the methods that also need the handle table.
    pub(crate) fn node(&self, ino: u64) -> Result<&Node, FsError> {
        self.tree.node(ino).ok_or(FsError::NotFound)
    }

    /// The inode of a named child of a directory node.
    pub(crate) fn child(&self, dir: &Node, name: &str) -> Option<u64> {
        self.tree.child(dir, name)
    }

    /// Resolve a component and return the spelling published by the Windows mount.
    #[cfg(windows)]
    pub fn lookup_windows(&self, parent: u64, name: &str) -> Result<(&str, u64), FsError> {
        let dir = self.node(parent)?;
        if FileKind::of(dir) != FileKind::Directory {
            return Err(FsError::NotDirectory);
        }
        Tree::windows_child(dir, name).ok_or(FsError::NotFound)
    }

    pub fn readdir(
        &self,
        ino: u64,
        offset: usize,
    ) -> Result<impl Iterator<Item = DirEntry<'_>>, FsError> {
        let dir = self.node(ino)?;
        if FileKind::of(dir) != FileKind::Directory {
            return Err(FsError::NotDirectory);
        }
        Ok([(".", ino), ("..", dir.parent)]
            .into_iter()
            .skip(offset)
            .chain(
                dir.children
                    .iter()
                    .skip(offset.saturating_sub(2))
                    .map(|(name, child)| (name.as_str(), *child)),
            )
            .enumerate()
            .filter(|(_, (_, ino))| self.tree.visible(*ino))
            .map(move |(index, (name, ino))| DirEntry {
                name,
                ino,
                kind: FileKind::of(self.tree.node(ino).unwrap()),
                next_offset: offset + index + 1,
            }))
    }

    /// Whether directory `dir` of this catalog holds `name` as the inode `ino`.
    pub fn lists(&self, dir: u64, name: &str, ino: u64) -> bool {
        self.tree
            .node(dir)
            .is_some_and(|dir| self.tree.child(dir, name) == Some(ino))
    }

    /// Identify an inode without opening it or sending an MCP request.
    pub fn inode_kind(&self, ino: u64) -> Result<InodeKind, FsError> {
        let entry = &self.node(ino)?.entry;
        Ok(match entry.kind {
            Kind::Directory => InodeKind::Directory,
            Kind::Tool(_) => InodeKind::Tool,
            Kind::Search(_) => InodeKind::Search,
            Kind::Resource(_) if self.tree.is_windows_skill_file(ino) => InodeKind::SkillFile,
            Kind::Resource(_) | Kind::Status => InodeKind::Resource,
        })
    }
}
