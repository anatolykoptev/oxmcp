// Modified in OxMCP.
use std::ops::Range;
use std::sync::Arc;

use nfs3_server::nfs3_types::nfs3::{fileid3, nfsstat3};
use oxmcp_vfs::FileKind;

pub const ROOT: fileid3 = 1;
const DOT: u64 = 1;
const DOTDOT: u64 = DOT + 1;

#[derive(Clone)]
pub struct Entry {
    pub ino: u64,
    pub parent: fileid3,
    pub name: Vec<u8>,
    pub kind: FileKind,
    // The number of the first catalog view that has this entry.
    since: u64,
    // The children in the order of their ids, which is the order of the listing and of its
    // cookies, and the same children by name for lookups.
    listed: Arc<[fileid3]>,
    named: Arc<[fileid3]>,
}

impl Entry {
    fn new(ino: u64, parent: fileid3, name: Vec<u8>, kind: FileKind, since: u64) -> Self {
        Self {
            ino,
            parent,
            name,
            kind,
            since,
            listed: Arc::default(),
            named: Arc::default(),
        }
    }
}

/// The file ids of a mount. An id is the position of its entry, and an entry is never removed
/// or moved: a catalog that grows only appends entries, so an id a client holds names the same
/// file for as long as the mount lives.
#[derive(Clone)]
pub struct Ids {
    entries: Vec<Entry>,
    number: u64,
}

impl Ids {
    /// The ids of the catalog view `number`, whose directories `children` lists.
    pub fn build<E, I: IntoIterator<Item = (u64, Vec<u8>, FileKind)>>(
        number: u64,
        children: impl FnMut(u64) -> Result<I, E>,
    ) -> Result<Self, E> {
        Self {
            entries: vec![Entry::new(
                ROOT,
                ROOT,
                Vec::new(),
                FileKind::Directory,
                number,
            )],
            number,
        }
        .grown(number, children)
    }

    /// The number of the catalog view these ids cover.
    pub fn number(&self) -> u64 {
        self.number
    }

    /// These ids with an entry added for every name that the catalog view `number` has and they
    /// do not. Entries that exist keep their ids, and a directory lists its new names after the
    /// old ones.
    pub fn grown<E, I: IntoIterator<Item = (u64, Vec<u8>, FileKind)>>(
        &self,
        number: u64,
        mut children: impl FnMut(u64) -> Result<I, E>,
    ) -> Result<Self, E> {
        let mut entries = self.entries.clone();
        let mut index = 0;
        // The entries appended on the way are visited too, so a new directory gets its children.
        while index < entries.len() {
            if entries[index].kind == FileKind::Directory {
                let parent = index as u64 + ROOT;
                let named = Arc::clone(&entries[index].named);
                let first = entries.len() as u64 + ROOT;
                for (ino, name, kind) in children(entries[index].ino)? {
                    let held = named
                        .binary_search_by(|&child| entries[(child - ROOT) as usize].name.cmp(&name))
                        .is_ok();
                    if !held {
                        entries.push(Entry::new(ino, parent, name, kind, number));
                    }
                }
                let added = first..entries.len() as u64 + ROOT;
                if !added.is_empty() {
                    let mut by_name: Vec<fileid3> =
                        named.iter().copied().chain(added.clone()).collect();
                    by_name.sort_by(|&left, &right| {
                        entries[(left - ROOT) as usize]
                            .name
                            .cmp(&entries[(right - ROOT) as usize].name)
                    });
                    entries[index].listed =
                        entries[index].listed.iter().copied().chain(added).collect();
                    entries[index].named = by_name.into();
                }
            }
            index += 1;
        }
        Ok(Self { entries, number })
    }

    pub fn entry(&self, id: fileid3) -> Result<&Entry, nfsstat3> {
        id.checked_sub(ROOT)
            .and_then(|index| usize::try_from(index).ok())
            .and_then(|index| self.entries.get(index))
            .ok_or(nfsstat3::NFS3ERR_STALE)
    }

    fn dir(&self, id: fileid3) -> Result<&Entry, nfsstat3> {
        let entry = self.entry(id)?;
        if entry.kind != FileKind::Directory {
            return Err(nfsstat3::NFS3ERR_NOTDIR);
        }
        Ok(entry)
    }

    fn since(&self, id: fileid3) -> u64 {
        self.entries[(id - ROOT) as usize].since
    }

    /// The child `name` of `dir` as the catalog view `number` has it.
    pub fn lookup(&self, dir: fileid3, name: &[u8], number: u64) -> Result<fileid3, nfsstat3> {
        let entry = self.dir(dir)?;
        match name {
            b"." => Ok(dir),
            b".." => Ok(entry.parent),
            _ => entry
                .named
                .binary_search_by(|&child| {
                    self.entries[(child - ROOT) as usize]
                        .name
                        .as_slice()
                        .cmp(name)
                })
                .map(|found| entry.named[found])
                .ok()
                .filter(|&child| self.since(child) <= number)
                .ok_or(nfsstat3::NFS3ERR_NOENT),
        }
    }

    /// The listing of `dir` after `cookie` as the catalog view `number` has it.
    pub fn page(&self, dir: fileid3, cookie: u64, number: u64) -> Result<Listing, nfsstat3> {
        let entry = self.dir(dir)?;
        // Children are appended in the order of their views, so the ones this view has come first.
        let visible = entry
            .listed
            .partition_point(|&child| self.since(child) <= number);
        Listing::new(
            dir,
            entry.parent,
            cookie,
            Arc::clone(&entry.listed),
            visible,
        )
    }
}

pub struct ListedEntry {
    pub id: fileid3,
    pub cookie: u64,
    pub dot: Option<&'static [u8]>,
}

pub struct Listing {
    dir: fileid3,
    parent: fileid3,
    dots: Range<u64>,
    listed: Arc<[fileid3]>,
    children: Range<usize>,
}

impl Listing {
    /// The first `visible` of the children `listed`, from the one after `cookie`.
    pub fn new(
        dir: fileid3,
        parent: fileid3,
        cookie: u64,
        listed: Arc<[fileid3]>,
        visible: usize,
    ) -> Result<Self, nfsstat3> {
        let after_dots = DOTDOT + 1;
        let (start, first) = match cookie {
            0 => (DOT, 0),
            DOT => (DOTDOT, 0),
            DOTDOT => (after_dots, 0),
            cookie => {
                let at = listed[..visible]
                    .binary_search(&(cookie - 1))
                    .map_err(|_| nfsstat3::NFS3ERR_BAD_COOKIE)?;
                (after_dots, at + 1)
            }
        };
        Ok(Self {
            dir,
            parent,
            dots: start..after_dots,
            listed,
            children: first..visible,
        })
    }
}

impl Iterator for Listing {
    type Item = ListedEntry;

    fn next(&mut self) -> Option<ListedEntry> {
        if let Some(cookie) = self.dots.next() {
            let (id, name): (_, &[u8]) = if cookie == DOT {
                (self.dir, b".")
            } else {
                (self.parent, b"..")
            };
            return Some(ListedEntry {
                id,
                cookie,
                dot: Some(name),
            });
        }
        self.children.next().map(|position| {
            let id = self.listed[position];
            ListedEntry {
                id,
                cookie: id + 1,
                dot: None,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FileKind::{Directory, File};

    type Child = (u64, &'static [u8], FileKind);
    type Listed = Vec<(u64, Vec<u8>, FileKind)>;

    fn children(
        catalog: &'static [(u64, &'static [Child])],
    ) -> impl FnMut(u64) -> Result<Listed, ()> {
        move |ino| {
            let (_, found) = catalog
                .iter()
                .find(|(parent, _)| *parent == ino)
                .unwrap_or_else(|| panic!("read children of {ino}"));
            Ok(found
                .iter()
                .map(|&(ino, name, kind)| (ino, name.to_vec(), kind))
                .collect())
        }
    }

    #[test]
    fn aliases_have_distinct_ids_and_paging_cookies() {
        let ids = Ids::build(
            0,
            children(&[
                (ROOT, &[(2, b"dir", Directory), (3, b"file", File)]),
                (2, &[(3, b"a", File), (3, b"b", File)]),
            ]),
        )
        .unwrap();
        let dir = ids.lookup(ROOT, b"dir", 0).unwrap();
        let root_file = ids.lookup(ROOT, b"file", 0).unwrap();
        let a = ids.lookup(dir, b"a", 0).unwrap();
        let b = ids.lookup(dir, b"b", 0).unwrap();
        assert_ne!(root_file, a);
        assert_ne!(a, b);
        assert_eq!(ids.entry(root_file).unwrap().ino, ids.entry(a).unwrap().ino);
        assert_eq!(ids.lookup(dir, b"..", 0).unwrap(), ROOT);
        assert!(ids.lookup(dir, b"A", 0).is_err());
        let first = |dir, cookie| ids.page(dir, cookie, 0).unwrap().next().unwrap();
        let dot = first(dir, 0);
        assert_eq!((dot.id, dot.dot), (dir, Some(b".".as_slice())));
        let dotdot = first(dir, dot.cookie);
        assert_eq!((dotdot.id, dotdot.dot), (ROOT, Some(b"..".as_slice())));
        let a_entry = first(dir, dotdot.cookie);
        assert_eq!(a_entry.id, a);
        let b_entry = first(dir, a_entry.cookie);
        assert_eq!(b_entry.id, b);
        assert!(ids.page(dir, b_entry.cookie, 0).unwrap().next().is_none());
        assert_eq!(first(ROOT, 0).id, ROOT);
        assert_eq!(first(ROOT, first(ROOT, 0).cookie).id, ROOT);
        assert!(matches!(
            ids.page(dir, root_file + 1, 0),
            Err(nfsstat3::NFS3ERR_BAD_COOKIE)
        ));
    }

    fn listed(ids: &Ids, dir: fileid3, number: u64) -> Vec<(fileid3, Vec<u8>)> {
        ids.page(dir, 0, number)
            .unwrap()
            .filter(|listed| listed.dot.is_none())
            .map(|listed| (listed.id, ids.entry(listed.id).unwrap().name.clone()))
            .collect()
    }

    // A directory that had no names at mount, a new directory with names of its own, and
    // a directory that gains a name next to one it already had.
    #[test]
    fn a_catalog_that_grows_keeps_every_id_and_cookie() {
        let before = Ids::build(
            0,
            children(&[
                (
                    ROOT,
                    &[
                        (2, b"empty", Directory),
                        (3, b"merged", Directory),
                        (4, b"status", File),
                    ],
                ),
                (2, &[]),
                (3, &[(5, b"m", File)]),
            ]),
        )
        .unwrap();
        let (empty, merged, status) = (
            before.lookup(ROOT, b"empty", 0).unwrap(),
            before.lookup(ROOT, b"merged", 0).unwrap(),
            before.lookup(ROOT, b"status", 0).unwrap(),
        );
        let m = before.lookup(merged, b"m", 0).unwrap();
        let cookie = before
            .page(merged, 0, 0)
            .unwrap()
            .last()
            .map(|listed| listed.cookie)
            .unwrap();

        let after = before
            .grown(
                1,
                children(&[
                    (
                        ROOT,
                        &[
                            (2, b"empty", Directory),
                            (3, b"merged", Directory),
                            (4, b"status", File),
                            (6, b"tools", Directory),
                        ],
                    ),
                    (2, &[(7, b"a", File), (8, b"sub", Directory)]),
                    (3, &[(5, b"m", File), (9, b"a", File)]),
                    (6, &[(10, b"t", File)]),
                    (8, &[(11, b"deep", File)]),
                ]),
            )
            .unwrap();
        assert_eq!(after.number(), 1);
        assert_eq!(after.lookup(ROOT, b"empty", 1).unwrap(), empty);
        assert_eq!(after.lookup(ROOT, b"merged", 1).unwrap(), merged);
        assert_eq!(after.lookup(ROOT, b"status", 1).unwrap(), status);
        assert_eq!(after.lookup(merged, b"m", 1).unwrap(), m);
        let sub = after.lookup(empty, b"sub", 1).unwrap();
        assert_eq!(after.entry(sub).unwrap().parent, empty);
        assert!(after.lookup(sub, b"deep", 1).is_ok());
        let tools = after.lookup(ROOT, b"tools", 1).unwrap();
        assert!(after.lookup(tools, b"t", 1).is_ok());

        // A name the new view added lists after the ones that were there, in either order of
        // names, and the cookie of the last old entry resumes with the new one.
        let a = after.lookup(merged, b"a", 1).unwrap();
        assert_eq!(
            listed(&after, merged, 1),
            [(m, b"m".to_vec()), (a, b"a".to_vec())]
        );
        let resumed: Vec<_> = after
            .page(merged, cookie, 1)
            .unwrap()
            .map(|listed| listed.id)
            .collect();
        assert_eq!(resumed, [a]);

        // A request that holds the older view sees what that view had.
        assert!(after.lookup(merged, b"a", 0).is_err());
        assert!(after.lookup(ROOT, b"tools", 0).is_err());
        assert_eq!(listed(&after, merged, 0), [(m, b"m".to_vec())]);
        assert_eq!(after.page(merged, cookie, 0).unwrap().count(), 0);
        assert!(matches!(
            after.page(merged, a + 1, 0),
            Err(nfsstat3::NFS3ERR_BAD_COOKIE)
        ));
    }
}
