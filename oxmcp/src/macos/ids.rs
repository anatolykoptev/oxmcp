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
    // The children in the order of their ids, which is the order of the listing and of its
    // cookies, and the same children by name for lookups.
    listed: Arc<[fileid3]>,
    named: Arc<[fileid3]>,
}

impl Entry {
    fn new(ino: u64, parent: fileid3, name: Vec<u8>, kind: FileKind) -> Self {
        Self {
            ino,
            parent,
            name,
            kind,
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
            entries: vec![Entry::new(ROOT, ROOT, Vec::new(), FileKind::Directory)],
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
                        entries.push(Entry::new(ino, parent, name, kind));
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

    /// Whether the catalog view behind `lists` has the entry `id`. `lists` takes the inode of a
    /// directory, a name and the inode the name has there. The held view is the only record of
    /// what it has: these ids can grow past it by more than one view at a time.
    pub fn visible(&self, id: fileid3, lists: impl Fn(u64, &[u8], u64) -> bool) -> bool {
        let entry = &self.entries[(id - ROOT) as usize];
        id == ROOT
            || lists(
                self.entries[(entry.parent - ROOT) as usize].ino,
                &entry.name,
                entry.ino,
            )
    }

    /// The child `name` of `dir` as the catalog view behind `lists` has it.
    pub fn lookup(
        &self,
        dir: fileid3,
        name: &[u8],
        lists: impl Fn(u64, &[u8], u64) -> bool,
    ) -> Result<fileid3, nfsstat3> {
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
                .filter(|&child| self.visible(child, &lists))
                .ok_or(nfsstat3::NFS3ERR_NOENT),
        }
    }

    /// The listing of `dir` after `cookie`, as the catalog view behind `lists` has it.
    pub fn page(
        &self,
        dir: fileid3,
        cookie: u64,
        lists: impl Fn(u64, &[u8], u64) -> bool,
    ) -> Result<Listing, nfsstat3> {
        let entry = self.dir(dir)?;
        let known = |child| self.visible(child, &lists);
        Listing::new(dir, entry.parent, cookie, Arc::clone(&entry.listed), known)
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
    /// The children `listed`, from the one after `cookie`, which must be one of them that
    /// `known` accepts.
    pub fn new(
        dir: fileid3,
        parent: fileid3,
        cookie: u64,
        listed: Arc<[fileid3]>,
        known: impl Fn(fileid3) -> bool,
    ) -> Result<Self, nfsstat3> {
        let after_dots = DOTDOT + 1;
        let (start, first) = match cookie {
            0 => (DOT, 0),
            DOT => (DOTDOT, 0),
            DOTDOT => (after_dots, 0),
            cookie => {
                let at = listed
                    .binary_search(&(cookie - 1))
                    .ok()
                    .filter(|_| known(cookie - 1))
                    .ok_or(nfsstat3::NFS3ERR_BAD_COOKIE)?;
                (after_dots, at + 1)
            }
        };
        Ok(Self {
            dir,
            parent,
            dots: start..after_dots,
            children: first..listed.len(),
            listed,
        })
    }
}

impl Listing {
    /// The next entry: the dots, then the children that `known` accepts.
    pub fn next_known(&mut self, known: impl Fn(fileid3) -> bool) -> Option<ListedEntry> {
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
        self.children
            .by_ref()
            .map(|position| self.listed[position])
            .find(|&id| known(id))
            .map(|id| ListedEntry {
                id,
                cookie: id + 1,
                dot: None,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FileKind::{Directory, File};

    type Child = (u64, &'static [u8], FileKind);
    type Catalog = &'static [(u64, &'static [Child])];
    type Listed = Vec<(u64, Vec<u8>, FileKind)>;

    fn children(catalog: Catalog) -> impl FnMut(u64) -> Result<Listed, ()> {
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

    /// What the view `catalog` has, as a request that holds it answers.
    fn lists(catalog: Catalog) -> impl Fn(u64, &[u8], u64) -> bool {
        move |dir, name, ino| {
            catalog.iter().any(|&(parent, found)| {
                parent == dir
                    && found
                        .iter()
                        .any(|&(found, called, _)| found == ino && called == name)
            })
        }
    }

    const ALIASES: Catalog = &[
        (ROOT, &[(2, b"dir", Directory), (3, b"file", File)]),
        (2, &[(3, b"a", File), (3, b"b", File)]),
    ];

    #[test]
    fn aliases_have_distinct_ids_and_paging_cookies() {
        let ids = Ids::build(0, children(ALIASES)).unwrap();
        let view = lists(ALIASES);
        let dir = ids.lookup(ROOT, b"dir", &view).unwrap();
        let root_file = ids.lookup(ROOT, b"file", &view).unwrap();
        let a = ids.lookup(dir, b"a", &view).unwrap();
        let b = ids.lookup(dir, b"b", &view).unwrap();
        assert_ne!(root_file, a);
        assert_ne!(a, b);
        assert_eq!(ids.entry(root_file).unwrap().ino, ids.entry(a).unwrap().ino);
        assert_eq!(ids.lookup(dir, b"..", &view).unwrap(), ROOT);
        assert!(ids.lookup(dir, b"A", &view).is_err());
        let first = |dir, cookie| read(&ids, dir, cookie, &view).unwrap().remove(0);
        let dot = first(dir, 0);
        assert_eq!((dot.id, dot.dot), (dir, Some(b".".as_slice())));
        let dotdot = first(dir, dot.cookie);
        assert_eq!((dotdot.id, dotdot.dot), (ROOT, Some(b"..".as_slice())));
        let a_entry = first(dir, dotdot.cookie);
        assert_eq!(a_entry.id, a);
        let b_entry = first(dir, a_entry.cookie);
        assert_eq!(b_entry.id, b);
        assert!(read(&ids, dir, b_entry.cookie, &view).unwrap().is_empty());
        assert_eq!(first(ROOT, 0).id, ROOT);
        assert_eq!(first(ROOT, first(ROOT, 0).cookie).id, ROOT);
        assert!(matches!(
            ids.page(dir, root_file + 1, &view),
            Err(nfsstat3::NFS3ERR_BAD_COOKIE)
        ));
    }

    /// What a request holding `view` reads of `dir` after `cookie`.
    fn read(
        ids: &Ids,
        dir: fileid3,
        cookie: u64,
        view: &impl Fn(u64, &[u8], u64) -> bool,
    ) -> Result<Vec<ListedEntry>, nfsstat3> {
        let mut listing = ids.page(dir, cookie, view)?;
        let mut read = Vec::new();
        while let Some(entry) = listing.next_known(|id| ids.visible(id, view)) {
            read.push(entry);
        }
        Ok(read)
    }

    /// The children of `dir` that a request holding the view `catalog` lists.
    fn listed(ids: &Ids, dir: fileid3, catalog: Catalog) -> Vec<(fileid3, Vec<u8>)> {
        read(ids, dir, 0, &lists(catalog))
            .unwrap()
            .into_iter()
            .filter(|listed| listed.dot.is_none())
            .map(|listed| (listed.id, ids.entry(listed.id).unwrap().name.clone()))
            .collect()
    }

    // A directory that had no names at mount, a new directory with names of its own, and
    // a directory that gains a name next to one it already had.
    const BEFORE: Catalog = &[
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
    ];

    const AFTER: Catalog = &[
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
    ];

    #[test]
    fn a_catalog_that_grows_keeps_every_id_and_cookie() {
        let before = Ids::build(0, children(BEFORE)).unwrap();
        let (older, newer) = (lists(BEFORE), lists(AFTER));
        let (empty, merged, status) = (
            before.lookup(ROOT, b"empty", &older).unwrap(),
            before.lookup(ROOT, b"merged", &older).unwrap(),
            before.lookup(ROOT, b"status", &older).unwrap(),
        );
        let m = before.lookup(merged, b"m", &older).unwrap();
        let cookie = read(&before, merged, 0, &older)
            .unwrap()
            .last()
            .map(|listed| listed.cookie)
            .unwrap();

        let after = before.grown(1, children(AFTER)).unwrap();
        assert_eq!(after.number(), 1);
        assert_eq!(after.lookup(ROOT, b"empty", &newer).unwrap(), empty);
        assert_eq!(after.lookup(ROOT, b"merged", &newer).unwrap(), merged);
        assert_eq!(after.lookup(ROOT, b"status", &newer).unwrap(), status);
        assert_eq!(after.lookup(merged, b"m", &newer).unwrap(), m);
        let sub = after.lookup(empty, b"sub", &newer).unwrap();
        assert_eq!(after.entry(sub).unwrap().parent, empty);
        assert!(after.lookup(sub, b"deep", &newer).is_ok());
        let tools = after.lookup(ROOT, b"tools", &newer).unwrap();
        assert!(after.lookup(tools, b"t", &newer).is_ok());

        // A name the new view added lists after the ones that were there, in either order of
        // names, and the cookie of the last old entry resumes with the new one.
        let a = after.lookup(merged, b"a", &newer).unwrap();
        assert_eq!(
            listed(&after, merged, AFTER),
            [(m, b"m".to_vec()), (a, b"a".to_vec())]
        );
        let resumed: Vec<_> = read(&after, merged, cookie, &newer)
            .unwrap()
            .into_iter()
            .map(|listed| listed.id)
            .collect();
        assert_eq!(resumed, [a]);

        // A request that holds the older view sees what that view had.
        assert!(after.lookup(merged, b"a", &older).is_err());
        assert!(after.lookup(ROOT, b"tools", &older).is_err());
        assert_eq!(listed(&after, merged, BEFORE), [(m, b"m".to_vec())]);
        assert!(matches!(
            after.page(merged, a + 1, &older),
            Err(nfsstat3::NFS3ERR_BAD_COOKIE)
        ));
    }

    // The first view adds `a` and `tools`. The second adds `b`, which its listing names before
    // `a`, and `late`.
    const FIRST: Catalog = &[
        (
            ROOT,
            &[
                (2, b"empty", Directory),
                (3, b"merged", Directory),
                (4, b"status", File),
                (6, b"tools", Directory),
            ],
        ),
        (2, &[]),
        (3, &[(5, b"m", File), (9, b"a", File)]),
        (6, &[(10, b"t", File)]),
    ];

    const SECOND: Catalog = &[
        (
            ROOT,
            &[
                (2, b"empty", Directory),
                (3, b"merged", Directory),
                (4, b"status", File),
                (6, b"tools", Directory),
                (12, b"late", File),
            ],
        ),
        (2, &[]),
        (3, &[(5, b"m", File), (13, b"b", File), (9, b"a", File)]),
        (6, &[(10, b"t", File), (14, b"u", File)]),
    ];

    #[test]
    fn a_table_that_skips_a_view_shows_that_view_what_it_had() {
        let at_mount = Ids::build(0, children(BEFORE)).unwrap();
        let (mount, first, second) = (lists(BEFORE), lists(FIRST), lists(SECOND));
        let merged = at_mount.lookup(ROOT, b"merged", &mount).unwrap();
        let m = at_mount.lookup(merged, b"m", &mount).unwrap();
        let cookie = read(&at_mount, merged, 0, &mount)
            .unwrap()
            .last()
            .map(|listed| listed.cookie)
            .unwrap();

        // The table meets the second view first, so no view numbered 1 ever grew it.
        let ids = at_mount.grown(2, children(SECOND)).unwrap();
        let (a, b) = (
            ids.lookup(merged, b"a", &second).unwrap(),
            ids.lookup(merged, b"b", &second).unwrap(),
        );
        assert!(b < a);
        let tools = ids.lookup(ROOT, b"tools", &first).unwrap();
        let t = ids.lookup(tools, b"t", &first).unwrap();

        assert_eq!(ids.lookup(merged, b"a", &first).unwrap(), a);
        assert!(ids.lookup(merged, b"b", &first).is_err());
        assert!(ids.lookup(ROOT, b"late", &first).is_err());
        assert!(ids.lookup(tools, b"u", &first).is_err());
        assert_eq!(
            listed(&ids, merged, FIRST),
            [(m, b"m".to_vec()), (a, b"a".to_vec())]
        );
        assert_eq!(listed(&ids, tools, FIRST), [(t, b"t".to_vec())]);
        let resumed: Vec<_> = read(&ids, merged, cookie, &first)
            .unwrap()
            .into_iter()
            .map(|listed| listed.id)
            .collect();
        assert_eq!(resumed, [a]);
        assert!(matches!(
            ids.page(merged, b + 1, &first),
            Err(nfsstat3::NFS3ERR_BAD_COOKIE)
        ));

        assert_eq!(
            listed(&ids, merged, SECOND),
            [(m, b"m".to_vec()), (b, b"b".to_vec()), (a, b"a".to_vec())]
        );
        assert!(ids.lookup(merged, b"a", &mount).is_err());
        assert_eq!(listed(&ids, merged, BEFORE), [(m, b"m".to_vec())]);
    }
}
