use std::time::SystemTime;

use crate::tree::{Kind, Node, Tree};
use crate::{DirEntry, FileKind, FsError, InodeKind};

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
            .map(move |(index, (name, ino))| DirEntry {
                name,
                ino,
                kind: FileKind::of(self.tree.node(ino).unwrap()),
                next_offset: offset + index + 1,
            }))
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
