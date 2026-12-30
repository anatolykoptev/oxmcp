// Modified in OxMCP.
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use nfs3_server::nfs3_types::nfs3::nfsstat3::*;
use nfs3_server::nfs3_types::nfs3::{
    FSF3_HOMOGENEOUS, FSINFO3resok, fattr3, filename3, ftype3, nfspath3, nfsstat3, nfstime3,
    post_op_attr, specdata3,
};
use nfs3_server::nfs3_types::rpc::auth_unix;
use nfs3_server::nfs3_types::xdr_codec::Opaque;
use nfs3_server::tcp::{after_jukebox_reply, after_reply};
use nfs3_server::vfs::{
    DirEntryPlus, FileHandleU64, NextResult, NfsReadFileSystem, ReadDirPlusIterator, ReadResult,
};
use oxmcp_ioctl::lookup::{Command, DIRECTORY, OpenName};
use oxmcp_vfs::{Attr, FileKind, FsError, InodeKind, ShareUsers, Vfs, View};
use tokio::sync::{Notify, Semaphore, TryAcquireError, watch};

use super::calls::{ACK_ID, Calls, DIRECTORY_ID};
use super::ids::{Ids, ListedEntry, Listing, ROOT};

const FETCH_SLOTS: usize = 6;
const FETCH_QUEUE: usize = 24;
const SNAPSHOT_WAITERS: usize = 6;
const SNAPSHOT_IDLE: Duration = Duration::from_secs(1);
const DISCLOSED_SIZE_HOLD: Duration = Duration::from_secs(2);
const HOLD: Duration = Duration::from_secs(3);
// With three 3-second holds and Darwin's 4, 8 and 16-second backoffs,
// the last retry arrives around 37 seconds. Leave time to publish the result.
const FETCH_WINDOW: Duration = Duration::from_secs(34);
const RETRY_GRACE: Duration = Duration::from_secs(16 + 2);
const MAX_READ: u32 = 1024 * 1024;

tokio::task_local! {
    /// A request keeps one snapshot. Only the request that waits for a missing catalog
    /// advances its view, before resolving a child and answering its attributes.
    static REQUEST_VIEW: RefCell<Arc<View>>;
    /// The authorized caller of the NFS call being served, for tool-call policy input.
    static CALLER: u32;
}

/// The caller of the request being served, established by `authorize`.
pub(super) fn request_uid() -> Option<u32> {
    CALLER.try_with(|uid| *uid).ok()
}

pub(super) fn request_caller() -> Option<oxmcp_vfs::Caller> {
    request_uid().map(|uid| oxmcp_vfs::Caller {
        uid,
        user: oxmcp_vfs::user_name(uid),
    })
}

struct Snapshot {
    vfs: Arc<Vfs>,
    ino: u64,
    fh: u64,
    immutable: bool,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        self.vfs.release(self.ino, self.fh);
    }
}

type FetchResult = Result<Arc<Snapshot>, nfsstat3>;

struct Disclosure<T> {
    snapshot: Arc<T>,
    until: Instant,
    pending: usize,
}

struct SnapshotReply<T> {
    snapshot: Arc<T>,
    attributes: bool,
}

struct Slot {
    state: Mutex<SlotState<Snapshot>>,
    ready: Notify,
}

impl Slot {
    fn reply(
        self: &Arc<Self>,
        result: Result<SnapshotReply<Snapshot>, nfsstat3>,
    ) -> Result<SnapshotReply<Snapshot>, nfsstat3> {
        let reply = result?;
        if reply.attributes {
            self.after_disclosure(&reply.snapshot);
        }
        Ok(reply)
    }

    fn after_disclosure(self: &Arc<Self>, snapshot: &Arc<Snapshot>) {
        let slot = self.clone();
        let snapshot = snapshot.clone();
        if let Err(hook) = after_reply(move |sent| {
            slot.state
                .lock()
                .unwrap()
                .finish_disclosure(&snapshot, Instant::now(), sent);
            slot.ready.notify_waiters();
        }) {
            hook(true);
        }
    }

    fn defer(self: &Arc<Self>, state: &mut SlotState<Snapshot>, now: Instant) -> nfsstat3 {
        state.defer(now);
        let slot = self.clone();
        let _ = after_jukebox_reply(move |sent| {
            if sent {
                slot.state.lock().unwrap().defer(Instant::now());
            }
        });
        NFS3ERR_JUKEBOX
    }
}

struct SlotState<T> {
    result: Option<Result<Arc<T>, nfsstat3>>,
    used: Instant,
    retry_until: Instant,
    deadline: Instant,
    // A refresh can run while Darwin still has the previously disclosed size.
    disclosed: Option<Disclosure<T>>,
}

impl<T> SlotState<T> {
    fn reusable(&self, now: Instant) -> bool {
        now < self.retry_until || now.duration_since(self.used) < SNAPSHOT_IDLE
    }

    fn adopt(&mut self, now: Instant, read: bool) -> Option<Result<SnapshotReply<T>, nfsstat3>> {
        if let Some(held) = self.held(now)
            && !self.is_current(&held.snapshot)
        {
            return read.then(|| {
                Ok(SnapshotReply {
                    snapshot: held.snapshot.clone(),
                    attributes: false,
                })
            });
        }
        let result = self.result.clone()?;
        match result {
            Ok(snapshot) => {
                if read || now < self.retry_until {
                    // A successful retry must leave time for ACCESS and READ.
                    self.used = now;
                }
                Some(Ok(SnapshotReply {
                    snapshot: self.disclose(snapshot, now),
                    attributes: true,
                }))
            }
            Err(error) => {
                self.retry_until = self.retry_until.min(now + SNAPSHOT_IDLE);
                Some(Err(error))
            }
        }
    }

    fn held(&self, now: Instant) -> Option<&Disclosure<T>> {
        self.disclosed
            .as_ref()
            .filter(|held| held.pending > 0 || now < held.until)
    }

    fn is_current(&self, snapshot: &Arc<T>) -> bool {
        matches!(&self.result, Some(Ok(current)) if Arc::ptr_eq(current, snapshot))
    }

    fn complete(&mut self, now: Instant, result: Result<Arc<T>, nfsstat3>) {
        self.used = self.held(now).map_or(now, |held| now.max(held.until));
        self.result = Some(result);
    }

    fn disclose(&mut self, snapshot: Arc<T>, now: Instant) -> Arc<T> {
        if let Some(held) = &mut self.disclosed
            && Arc::ptr_eq(&held.snapshot, &snapshot)
        {
            held.pending += 1;
        } else {
            debug_assert!(self.held(now).is_none());
            self.disclosed = Some(Disclosure {
                snapshot: snapshot.clone(),
                until: now,
                pending: 1,
            });
        }
        snapshot
    }

    fn finish_disclosure(&mut self, snapshot: &Arc<T>, now: Instant, sent: bool) {
        let refresh_ready = self.result.is_some() && !self.is_current(snapshot);
        if let Some(held) = &mut self.disclosed
            && Arc::ptr_eq(&held.snapshot, snapshot)
        {
            held.pending -= 1;
            if sent {
                held.until = held.until.max(now + DISCLOSED_SIZE_HOLD);
                if refresh_ready {
                    self.used = self.used.max(held.until);
                }
            }
        }
    }

    fn retain(&mut self, now: Instant) -> bool {
        if self.held(now).is_none() {
            self.disclosed = None;
        }
        self.disclosed.is_some() || self.reusable(now)
    }

    fn defer(&mut self, now: Instant) {
        self.retry_until = self.retry_until.max(now + RETRY_GRACE);
    }

    fn listing_snapshot(&mut self, now: Instant) -> Option<Arc<T>> {
        let snapshot = self
            .result
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .filter(|_| self.reusable(now))?
            .clone();
        if self
            .held(now)
            .is_some_and(|held| !Arc::ptr_eq(&held.snapshot, &snapshot))
        {
            return None;
        }
        Some(self.disclose(snapshot, now))
    }
}

struct FetchQueue {
    admitted: Arc<Semaphore>,
    running: Arc<Semaphore>,
}

impl FetchQueue {
    fn new(running: usize, queued: usize) -> Self {
        Self {
            admitted: Arc::new(Semaphore::new(running + queued)),
            running: Arc::new(Semaphore::new(running)),
        }
    }

    fn submit<T, F: Future<Output = Result<T, nfsstat3>>>(
        &self,
        deadline: Instant,
        fetch: F,
    ) -> Result<impl Future<Output = Result<T, nfsstat3>> + use<T, F>, nfsstat3> {
        if Instant::now() >= deadline {
            return Err(NFS3ERR_IO);
        }
        let pending = self
            .admitted
            .clone()
            .try_acquire_owned()
            .map_err(|err| match err {
                TryAcquireError::NoPermits => NFS3ERR_JUKEBOX,
                TryAcquireError::Closed => NFS3ERR_IO,
            })?;
        let running = self.running.clone();
        Ok(async move {
            let _pending = pending;
            tokio::time::timeout_at(deadline.into(), async move {
                let _running = running.acquire_owned().await.map_err(|_| NFS3ERR_IO)?;
                if Instant::now() >= deadline {
                    return Err(NFS3ERR_IO);
                }
                let result = fetch.await;
                if Instant::now() < deadline {
                    result
                } else {
                    Err(NFS3ERR_IO)
                }
            })
            .await
            .map_err(|_| NFS3ERR_IO)?
        })
    }
}

pub struct Adapter {
    vfs: Arc<Vfs>,
    ids: Mutex<Arc<Ids>>,
    calls: Calls,
    uid: u32,
    gid: u32,
    mounted: nfstime3,
    snapshots: Mutex<HashMap<(u64, u64), Arc<Slot>>>,
    fetches: FetchQueue,
    snapshot_waiters: Semaphore,
    stopping: watch::Sender<bool>,
    #[cfg(test)]
    views: std::sync::atomic::AtomicUsize,
}

impl Adapter {
    pub fn new(vfs: Arc<Vfs>, share_users: Option<ShareUsers>) -> Result<Self, FsError> {
        let view = vfs.view();
        let ids = Ids::build(view.number(), |ino| children(&view, ino))?;
        // SAFETY: these getters take no arguments.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        Ok(Self {
            vfs,
            ids: Mutex::new(Arc::new(ids)),
            calls: Calls::new(share_users, uid),
            uid,
            gid,
            mounted: nfs_time(SystemTime::now()),
            snapshots: Mutex::default(),
            fetches: FetchQueue::new(FETCH_SLOTS, FETCH_QUEUE),
            snapshot_waiters: Semaphore::new(SNAPSHOT_WAITERS),
            stopping: watch::channel(false).0,
            #[cfg(test)]
            views: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Take a view from the `Vfs`. Everything that does so goes through here, so a test can
    /// count what a request costs.
    fn take_view(&self) -> Arc<View> {
        #[cfg(test)]
        self.views
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.vfs.view()
    }

    /// The view of the NFS call being served; a call made outside `scope_request` (the direct
    /// calls of the tests) takes its own.
    fn request_view(&self) -> Arc<View> {
        REQUEST_VIEW
            .try_with(|view| Arc::clone(&view.borrow()))
            .unwrap_or_else(|_| self.take_view())
    }

    async fn directory_view(
        &self,
        dir: u64,
        name: Option<&[u8]>,
    ) -> Result<(Arc<View>, Arc<Ids>), nfsstat3> {
        let view = self.request_view();
        let ids = self.ids(&view)?;
        if dir < DIRECTORY_ID
            && let Some(wait) = self
                .vfs
                .request_catalog(ids.entry(dir)?.ino, name, Some(&view))
        {
            // Only the reader times out. Discovery belongs to the mount and continues.
            tokio::time::timeout(HOLD, wait)
                .await
                .map_err(|_| NFS3ERR_JUKEBOX)?;
            let next = self.take_view();
            let ids = self.ids(&next)?;
            // Direct adapter calls have no surrounding RPC to update.
            let _ = REQUEST_VIEW.try_with(|slot| slot.replace(Arc::clone(&next)));
            return Ok((next, ids));
        }
        Ok((view, ids))
    }

    /// The file ids for `view`. A catalog that grew since the ids were built gets entries for its
    /// new names; the ids that exist do not change.
    fn ids(&self, view: &View) -> Result<Arc<Ids>, nfsstat3> {
        let mut held = self.ids.lock().unwrap();
        if held.number() < view.number() {
            *held = Arc::new(
                held.grown(view.number(), |ino| children(view, ino))
                    .map_err(filesystem_error)?,
            );
        }
        Ok(Arc::clone(&held))
    }

    pub fn expire(&self) {
        self.calls.expire();
        let now = Instant::now();
        self.snapshots.lock().unwrap().retain(|_, slot| {
            let retained = slot.state.lock().unwrap().retain(now);
            retained || Arc::strong_count(slot) > 1
        });
    }

    pub fn shutdown(&self) {
        self.calls.shutdown();
        self.stopping.send_replace(true);
        self.snapshots.lock().unwrap().clear();
    }

    async fn snapshot(
        &self,
        view: &Arc<View>,
        ino: u64,
        read: bool,
    ) -> Result<SnapshotReply<Snapshot>, nfsstat3> {
        let request_timeout = self
            .vfs
            .fetch_request_timeout(view, ino)
            .map_err(filesystem_error)?;
        let cap = |window: Duration| request_timeout.map_or(window, |timeout| window.min(timeout));
        let hold_until = Instant::now() + cap(HOLD);
        let mut stop = self.stopping.subscribe();
        if *stop.borrow() {
            return Err(NFS3ERR_IO);
        }
        let resource = request_timeout.is_some();
        let slot = {
            let mut snapshots = self.snapshots.lock().unwrap();
            let now = Instant::now();
            let key = slot_key(view, ino);
            let existing = snapshots.get(&key);
            let slot = existing.cloned().unwrap_or_else(|| {
                Arc::new(Slot {
                    state: Mutex::new(SlotState {
                        result: None,
                        retry_until: now,
                        used: now,
                        deadline: now,
                        disclosed: None,
                    }),
                    ready: Notify::new(),
                })
            });
            let mut state = slot.state.lock().unwrap();
            if read && state.held(now).is_some()
                || state.result.as_ref().is_some_and(|result| {
                    state.reusable(now) || result.as_ref().is_ok_and(|snapshot| snapshot.immutable)
                })
            {
                if let Some(result) = state.adopt(now, read) {
                    drop(state);
                    return slot.reply(result);
                }
            } else if existing.is_none() || state.result.is_some() {
                let deadline = now + cap(FETCH_WINDOW);
                let fetch = if resource {
                    Some(
                        self.fetches
                            .submit(deadline, open_snapshot(self.vfs.clone(), view.clone(), ino))?,
                    )
                } else {
                    None
                };
                state.result = None;
                state.retry_until = now;
                state.deadline = deadline;
                if existing.is_none() {
                    snapshots.insert(key, slot.clone());
                }
                let fetching = slot.clone();
                let vfs = self.vfs.clone();
                let view = view.clone();
                let mut stop = stop.clone();
                tokio::spawn(async move {
                    let result = tokio::select! {
                        biased;
                        _ = stop.wait_for(|stop| *stop) => Err(NFS3ERR_IO),
                        result = async {
                            match fetch {
                                Some(fetch) => fetch.await,
                                None => open_snapshot(vfs, view, ino).await,
                            }
                        } => result,
                    };
                    let mut state = fetching.state.lock().unwrap();
                    state.complete(Instant::now(), result);
                    fetching.ready.notify_waiters();
                });
            }
            drop(state);
            slot
        };
        let mut permit = None;
        loop {
            let ready = slot.ready.notified();
            let wake = {
                let now = Instant::now();
                let mut state = slot.state.lock().unwrap();
                if let Some(result) = state.adopt(now, read) {
                    drop(state);
                    return slot.reply(result);
                }
                let wake = if state.result.is_none() && now < state.deadline {
                    state.deadline.min(hold_until)
                } else if let Some(held) = state.held(now) {
                    if held.pending > 0 {
                        hold_until
                    } else {
                        held.until
                    }
                } else {
                    return Err(NFS3ERR_IO);
                };
                if now >= hold_until || wake > hold_until {
                    return Err(slot.defer(&mut state, now));
                }
                if resource && permit.is_none() {
                    let Ok(acquired) = self.snapshot_waiters.try_acquire() else {
                        return Err(slot.defer(&mut state, now));
                    };
                    permit = Some(acquired);
                }
                wake
            };
            tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => return Err(NFS3ERR_IO),
                _ = tokio::time::timeout_at(wake.into(), ready) => {}
            }
        }
    }

    fn listing_attrs(&self, view: &View, id: u64, ino: u64) -> Result<Option<fattr3>, nfsstat3> {
        if !self.is_resource(view, ino)? {
            return self.attrs(view, id, ino, None).map(Some);
        }
        let Some(slot) = self
            .snapshots
            .lock()
            .unwrap()
            .get(&slot_key(view, ino))
            .cloned()
        else {
            return Ok(None);
        };
        let snapshot = slot.state.lock().unwrap().listing_snapshot(Instant::now());
        snapshot
            .map(|snapshot| {
                slot.after_disclosure(&snapshot);
                self.attrs(view, id, ino, Some(snapshot.fh))
            })
            .transpose()
    }

    fn attrs(&self, view: &View, id: u64, ino: u64, fh: Option<u64>) -> Result<fattr3, nfsstat3> {
        let Attr {
            size,
            perm,
            kind,
            nlink,
            timestamp,
            modified,
            ..
        } = self.vfs.attr(view, ino, fh).map_err(filesystem_error)?;
        let mut attr = self.attributes(id, kind, size, perm.into());
        attr.nlink = if kind == FileKind::Directory {
            nlink
        } else {
            1
        };
        attr.atime = nfs_time(timestamp);
        attr.mtime = nfs_time(modified);
        attr.ctime = attr.mtime;
        Ok(attr)
    }

    fn attributes(&self, id: u64, kind: FileKind, size: u64, mode: u32) -> fattr3 {
        fattr3 {
            type_: match kind {
                FileKind::Directory => ftype3::NF3DIR,
                FileKind::File => ftype3::NF3REG,
            },
            nlink: if kind == FileKind::Directory { 2 } else { 1 },
            mode,
            uid: self.uid,
            gid: self.gid,
            size,
            used: size,
            rdev: specdata3::default(),
            fsid: 1,
            fileid: id,
            atime: self.mounted,
            mtime: self.mounted,
            ctime: self.mounted,
        }
    }

    fn is_resource(&self, view: &View, ino: u64) -> Result<bool, nfsstat3> {
        Ok(matches!(
            view.inode_kind(ino).map_err(filesystem_error)?,
            InodeKind::Resource | InodeKind::SkillFile
        ))
    }

    async fn lookup_id(&self, dir: u64, name: &[u8]) -> Result<u64, nfsstat3> {
        if dir < DIRECTORY_ID {
            if dir == ROOT && name == DIRECTORY.as_bytes() {
                return Ok(DIRECTORY_ID);
            }
            let (view, ids) = self.directory_view(dir, Some(name)).await?;
            let found = ids.lookup(dir, name, lists(&view));
            if name == b"tools" && matches!(found, Err(NFS3ERR_NOENT)) {
                self.vfs.request_tools(ids.entry(dir)?.ino);
            }
            return found;
        }
        if dir > ACK_ID && !Calls::is_result(dir) && name == b"close" {
            return self.calls.close(dir);
        }
        self.calls.check_dir(dir)?;
        match name {
            b"." => return Ok(dir),
            b".." => {
                return Ok(if dir == DIRECTORY_ID {
                    ROOT
                } else {
                    DIRECTORY_ID
                });
            }
            _ => {}
        }
        let name = std::str::from_utf8(name).map_err(|_| NFS3ERR_NOENT)?;
        let view = self.request_view();
        if dir == DIRECTORY_ID {
            let open = OpenName::parse(name).ok_or(NFS3ERR_NOENT)?;
            let ino = self.ids(&view)?.entry(open.tool)?.ino;
            if view.inode_kind(ino).map_err(filesystem_error)? != InodeKind::Tool {
                return Err(NFS3ERR_NOENT);
            }
            return self.calls.open(open, ino);
        }
        let command = Command::parse(name).ok_or(NFS3ERR_NOENT)?;
        self.calls.command(&self.vfs, &view, dir, command).await
    }

    async fn read_id(
        &self,
        id: u64,
        offset: u64,
        count: u32,
    ) -> Result<(post_op_attr, Vec<u8>, bool), nfsstat3> {
        let view = self.request_view();
        let count = count.min(MAX_READ);
        let (attr, bytes, include_attr) = if id < DIRECTORY_ID {
            let ids = self.ids(&view)?;
            let (ino, kind) = {
                let entry = ids.entry(id)?;
                (entry.ino, entry.kind)
            };
            if kind == FileKind::Directory {
                return Err(NFS3ERR_ISDIR);
            }
            let SnapshotReply {
                snapshot,
                attributes,
            } = self.snapshot(&view, ino, true).await?;
            let attr = self.attrs(&view, id, ino, Some(snapshot.fh))?;
            let bytes = self
                .vfs
                .read(&view, ino, snapshot.fh, offset, count)
                .map_err(filesystem_error)?;
            (attr, bytes.as_ref().to_vec(), attributes)
        } else if Calls::is_result(id) {
            self.calls.result(id, true, |packet| {
                (
                    self.attributes(id, FileKind::File, packet.size(), 0o400),
                    packet.read(offset, count),
                    true,
                )
            })?
        } else if id == ACK_ID {
            (
                self.attributes(id, FileKind::File, 0, 0o400),
                Vec::new(),
                true,
            )
        } else {
            self.calls.check_dir(id)?;
            return Err(NFS3ERR_ISDIR);
        };
        let eof = offset.saturating_add(bytes.len() as u64) >= attr.size;
        let attr = if include_attr {
            post_op_attr::Some(attr)
        } else {
            post_op_attr::None
        };
        Ok((attr, bytes, eof))
    }
}

pub struct NfsAdapter(pub Arc<Adapter>);

impl NfsReadFileSystem for NfsAdapter {
    type Handle = FileHandleU64;

    fn root_dir(&self) -> Self::Handle {
        ROOT.into()
    }

    fn scope_request<F>(
        &self,
        auth: &auth_unix,
        request: F,
    ) -> impl Future<Output = F::Output> + Send
    where
        F: Future + Send,
    {
        let uid = auth.uid;
        REQUEST_VIEW.scope(RefCell::new(self.0.take_view()), async move {
            if self.0.calls.sharing() {
                CALLER.scope(uid, request).await
            } else {
                request.await
            }
        })
    }

    fn authorize(&self, auth: Option<&auth_unix>) -> bool {
        auth.is_some_and(|auth| self.0.calls.authorize(auth))
    }

    async fn lookup(
        &self,
        dir: &Self::Handle,
        name: &filename3<'_>,
    ) -> Result<Self::Handle, nfsstat3> {
        self.0
            .lookup_id(dir.as_u64(), name.0.as_ref())
            .await
            .map(Into::into)
    }

    async fn getattr(&self, handle: &Self::Handle) -> Result<fattr3, nfsstat3> {
        let id = handle.as_u64();
        let fs = &self.0;
        if id < DIRECTORY_ID {
            let view = fs.request_view();
            let ino = fs.ids(&view)?.entry(id)?.ino;
            let snapshot = if fs.is_resource(&view, ino)? {
                Some(fs.snapshot(&view, ino, false).await?.snapshot.fh)
            } else {
                None
            };
            return fs.attrs(&view, id, ino, snapshot);
        }
        if Calls::is_result(id) {
            return fs.calls.result(id, false, |packet| {
                fs.attributes(id, FileKind::File, packet.size(), 0o400)
            });
        }
        if id == ACK_ID {
            return Ok(fs.attributes(id, FileKind::File, 0, 0o400));
        }
        fs.calls.check_dir(id)?;
        Ok(fs.attributes(id, FileKind::Directory, 0, 0o500))
    }

    async fn read(
        &self,
        handle: &Self::Handle,
        offset: u64,
        count: u32,
    ) -> Result<(Vec<u8>, bool), nfsstat3> {
        self.0
            .read_id(handle.as_u64(), offset, count)
            .await
            .map(|(_, bytes, eof)| (bytes, eof))
    }

    async fn read_with_attributes(
        &self,
        handle: &Self::Handle,
        offset: u64,
        count: u32,
    ) -> ReadResult {
        self.0
            .read_id(handle.as_u64(), offset, count)
            .await
            .map_err(|error| (error, post_op_attr::None))
    }

    async fn readdirplus(
        &self,
        dir: &Self::Handle,
        cookie: u64,
    ) -> Result<impl ReadDirPlusIterator<Self::Handle>, nfsstat3> {
        let id = dir.as_u64();
        let (view, ids) = self.0.directory_view(id, None).await?;
        let children = if id < DIRECTORY_ID {
            ids.page(id, cookie, lists(&view))?
        } else {
            self.0.calls.check_dir(id)?;
            let parent = if id == DIRECTORY_ID {
                ROOT
            } else {
                DIRECTORY_ID
            };
            Listing::new(id, parent, cookie, Arc::default(), |_| false)?
        };
        Ok(Entries {
            adapter: &self.0,
            view,
            ids,
            children,
        })
    }

    async fn readlink(&self, _id: &Self::Handle) -> Result<nfspath3<'_>, nfsstat3> {
        Err(NFS3ERR_INVAL)
    }

    async fn fsinfo(&self, handle: &Self::Handle) -> Result<FSINFO3resok, nfsstat3> {
        Ok(FSINFO3resok {
            obj_attributes: post_op_attr::Some(self.getattr(handle).await?),
            rtmax: MAX_READ,
            rtpref: 128 * 1024,
            rtmult: 4096,
            wtmax: 0,
            wtpref: 0,
            wtmult: 0,
            dtpref: 16 * 1024,
            maxfilesize: u64::MAX,
            time_delta: nfstime3 {
                seconds: 0,
                nseconds: 1,
            },
            properties: FSF3_HOMOGENEOUS,
        })
    }
}

struct Entries<'a> {
    adapter: &'a Adapter,
    view: Arc<View>,
    ids: Arc<Ids>,
    children: Listing,
}

impl Entries<'_> {
    fn entry(&self, entry: ListedEntry) -> Result<DirEntryPlus<FileHandleU64>, nfsstat3> {
        let ListedEntry { id, cookie, dot } = entry;
        let (name, name_attributes) = if id < DIRECTORY_ID {
            let target = self.ids.entry(id)?;
            let name = dot.map_or(target.name.as_slice(), |name| name).to_vec();
            (
                name,
                self.adapter.listing_attrs(&self.view, id, target.ino)?,
            )
        } else {
            let attr = self.adapter.attributes(id, FileKind::Directory, 0, 0o500);
            (dot.unwrap().to_vec(), Some(attr))
        };
        Ok(DirEntryPlus {
            fileid: id,
            name: filename3(Opaque::owned(name)),
            cookie,
            name_attributes,
            name_handle: Some(id.into()),
        })
    }
}

impl ReadDirPlusIterator<FileHandleU64> for Entries<'_> {
    async fn next(&mut self) -> NextResult<DirEntryPlus<FileHandleU64>> {
        let lists = lists(&self.view);
        match self.children.next_known(|id| self.ids.visible(id, &lists)) {
            Some(id) => match self.entry(id) {
                Ok(entry) => NextResult::Ok(entry),
                Err(error) => NextResult::Err(error),
            },
            None => NextResult::Eof,
        }
    }
}

async fn open_snapshot(vfs: Arc<Vfs>, view: Arc<View>, ino: u64) -> FetchResult {
    let opened = vfs.open(&view, ino).await.map_err(filesystem_error)?;
    Ok(Arc::new(Snapshot {
        vfs,
        ino,
        fh: opened.fh,
        immutable: opened.immutable,
    }))
}

/// The script of `search` lists the catalog, so each view has its own; every other file is the
/// same in all of them.
fn slot_key(view: &View, ino: u64) -> (u64, u64) {
    let search = view.inode_kind(ino) == Ok(InodeKind::Search);
    (ino, if search { view.number() } else { 0 })
}

/// What a catalog view has below a directory, as `Ids` asks for it.
fn lists(view: &View) -> impl Fn(u64, &[u8], u64) -> bool + '_ {
    move |dir, name, ino| std::str::from_utf8(name).is_ok_and(|name| view.lists(dir, name, ino))
}

fn children(
    view: &View,
    ino: u64,
) -> Result<impl Iterator<Item = (u64, Vec<u8>, FileKind)> + '_, FsError> {
    view.readdir(ino, 2)
        .map(|entries| entries.map(|entry| (entry.ino, entry.name.as_bytes().to_vec(), entry.kind)))
}

fn filesystem_error(error: FsError) -> nfsstat3 {
    match error {
        FsError::NotFound | FsError::BadHandle => NFS3ERR_STALE,
        FsError::NotDirectory => NFS3ERR_NOTDIR,
        FsError::IsDirectory => NFS3ERR_ISDIR,
        _ => NFS3ERR_IO,
    }
}

fn nfs_time(time: SystemTime) -> nfstime3 {
    let elapsed = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    nfstime3 {
        seconds: u32::try_from(elapsed.as_secs()).unwrap_or(u32::MAX),
        nseconds: elapsed.subsec_nanos(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn local_scripts_ignore_the_first_servers_fetch_timeout() {
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let mut args = [
            "/mount",
            "--server",
            "fixture",
            "stdio://",
            "--request-timeout",
            "0.000000001",
            "--command",
            "python3",
        ]
        .map(std::ffi::OsString::from)
        .to_vec();
        args.push(fixture.into());
        let (_, servers, timeout, _) = oxmcp_vfs::parse_mount(&args).unwrap();
        let mut options = oxmcp_vfs::MountOptions::posix("oxmcp-tool");
        options.request_timeout = timeout;
        let (vfs, sessions) = Vfs::connect(servers, options, None).await.unwrap();
        let adapter = Adapter::new(vfs, None).unwrap();

        let search = adapter.lookup_id(ROOT, b"search").await.unwrap();
        let server = adapter.lookup_id(ROOT, b"fixture").await.unwrap();
        let tools = adapter.lookup_id(server, b"tools").await.unwrap();
        let tool = adapter.lookup_id(tools, b"do_stuff").await.unwrap();
        for id in [search, tool] {
            let (_, bytes, eof) = adapter.read_id(id, 0, MAX_READ).await.unwrap();
            assert!(bytes.starts_with(b"#!/bin/bash\n"));
            assert!(eof);
        }
        adapter.shutdown();
        sessions.shutdown().await.unwrap();
    }

    /// One NFS RPC over an in-memory stream to the real server loop, so the call goes through the
    /// vendored dispatch that establishes the per-call view.
    async fn rpc(
        client: &mut tokio::io::DuplexStream,
        xid: u32,
        program: (u32, u32, u32),
        args: &impl nfs3_server::nfs3_types::xdr_codec::Pack,
    ) -> Vec<u8> {
        // SAFETY: geteuid takes no arguments.
        rpc_as(client, xid, program, args, unsafe { libc::geteuid() }).await
    }

    async fn rpc_as(
        client: &mut tokio::io::DuplexStream,
        xid: u32,
        program: (u32, u32, u32),
        args: &impl nfs3_server::nfs3_types::xdr_codec::Pack,
        uid: u32,
    ) -> Vec<u8> {
        use nfs3_server::nfs3_types::rpc::fragment_header;
        use nfs3_server::nfs3_types::xdr_codec::Pack;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut body = Vec::new();
        // AUTH_UNIX as the given uid, then a null verifier.
        let credential = [1, 20, 0, 0, uid, 0, 0, 0, 0];
        for word in [xid, 0, 2, program.0, program.1, program.2]
            .into_iter()
            .chain(credential)
        {
            word.pack(&mut body).unwrap();
        }
        args.pack(&mut body).unwrap();
        let mut frame = fragment_header::new(u32::try_from(body.len()).unwrap(), true)
            .into_xdr_buf()
            .to_vec();
        frame.extend(body);
        client.write_all(&frame).await.unwrap();
        let mut header = [0; 4];
        client.read_exact(&mut header).await.unwrap();
        let mut reply = vec![0; (u32::from_be_bytes(header) & 0x7fff_ffff) as usize];
        client.read_exact(&mut reply).await.unwrap();
        // Skip the accepted-reply header: xid, REPLY, MSG_ACCEPTED, verifier flavor and length,
        // SUCCESS.
        reply.split_off(24)
    }

    #[tokio::test]
    async fn a_slow_lazy_lookup_allows_retry_and_overlapping_readers() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let args: Vec<std::ffi::OsString> = [
            "--lazy-start".as_ref(),
            "--cache-dir".as_ref(),
            cache.as_os_str(),
            "stdio://".as_ref(),
            "/mount".as_ref(),
            "--".as_ref(),
            "python3".as_ref(),
            fixture.as_os_str(),
            "--modern".as_ref(),
            "--hold-list".as_ref(),
            dir.path().as_os_str(),
        ]
        .map(std::ffi::OsString::from)
        .into();
        let (_, servers, timeout, _) = oxmcp_vfs::parse_mount(&args).unwrap();
        let options = crate::macos::mount_options("oxmcp-tool".into(), timeout);
        let (vfs, sessions) = Vfs::connect(servers, options, None).await.unwrap();
        let adapter = Arc::new(Adapter::new(vfs, None).unwrap());
        let nfs = NfsAdapter(Arc::clone(&adapter));
        let user = auth(adapter.uid);

        // The second RPC takes its view before the first one finishes discovery.
        let delayed = nfs.scope_request(&user, async {
            let tools = adapter.lookup_id(ROOT, b"tools").await?;
            adapter.lookup_id(tools, b"do_stuff").await
        });
        let first = tokio::time::timeout(HOLD * 2, adapter.lookup_id(ROOT, b"tools")).await;
        std::fs::write(dir.path().join("release"), []).unwrap();
        assert!(matches!(first, Ok(Err(NFS3ERR_JUKEBOX))), "{first:?}");
        assert!(dir.path().join("started").exists());
        let tools = adapter.lookup_id(ROOT, b"tools").await.unwrap();
        let expected = adapter.lookup_id(tools, b"do_stuff").await.unwrap();
        let result = delayed.await;
        sessions.shutdown().await.unwrap();
        assert_eq!(
            result,
            Ok(expected),
            "an overlapping lookup lost the first catalog"
        );
    }

    /// Every NFS call takes exactly one view from the `Vfs`: LOOKUP (parent `getattr`, `lookup`,
    /// child `getattr`) and READDIRPLUS (directory `getattr`, then the entries) answer from one.
    #[tokio::test]
    async fn an_nfs_call_takes_one_view() {
        use nfs3_server::nfs3_types::nfs3::{
            self, LOOKUP3args, LOOKUP3res, NFS_PROGRAM, READDIRPLUS3args, READDIRPLUS3res,
            cookieverf3, diropargs3,
        };
        use nfs3_server::nfs3_types::xdr_codec::Unpack;
        use std::sync::atomic::Ordering::Relaxed;

        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let mut args = [
            "/mount",
            "--server",
            "fixture",
            "stdio://",
            "--command",
            "python3",
        ]
        .map(std::ffi::OsString::from)
        .to_vec();
        args.push(fixture.into());
        let (_, servers, _, _) = oxmcp_vfs::parse_mount(&args).unwrap();
        let (vfs, sessions) =
            Vfs::connect(servers, oxmcp_vfs::MountOptions::posix("oxmcp-tool"), None)
                .await
                .unwrap();
        let adapter = Arc::new(Adapter::new(vfs, None).unwrap());
        let (mut client, server, root) = serve(&adapter).await;

        let views = || adapter.views.load(Relaxed);
        let nfs = |proc: NFS_PROGRAM| (nfs3::PROGRAM, nfs3::VERSION, proc as u32);

        let before = views();
        let lookup = LOOKUP3args {
            what: diropargs3 {
                dir: root.clone(),
                name: b"fixture".as_slice().into(),
            },
        };
        let reply = rpc(&mut client, 2, nfs(NFS_PROGRAM::NFSPROC3_LOOKUP), &lookup).await;
        let (LOOKUP3res::Ok(_), _) = LOOKUP3res::unpack(&mut reply.as_slice()).unwrap() else {
            panic!("lookup failed");
        };
        assert_eq!(views() - before, 1, "LOOKUP");

        let before = views();
        let readdir = READDIRPLUS3args {
            dir: root,
            cookie: 0,
            cookieverf: cookieverf3([0; 8]),
            dircount: 4096,
            maxcount: 65536,
        };
        let reply = rpc(
            &mut client,
            3,
            nfs(NFS_PROGRAM::NFSPROC3_READDIRPLUS),
            &readdir,
        )
        .await;
        let (READDIRPLUS3res::Ok(_), _) = READDIRPLUS3res::unpack(&mut reply.as_slice()).unwrap()
        else {
            panic!("readdirplus failed");
        };
        assert_eq!(views() - before, 1, "READDIRPLUS");

        server.abort();
        adapter.shutdown();
        sessions.shutdown().await.unwrap();
    }

    /// Serves the adapter over an in-memory stream and mounts it: the client end, the server task
    /// and the root handle.
    async fn serve(
        adapter: &Arc<Adapter>,
    ) -> (
        tokio::io::DuplexStream,
        tokio::task::JoinHandle<()>,
        nfs3_server::nfs3_types::nfs3::nfs_fh3,
    ) {
        use nfs3_server::nfs3_types::mount;
        use nfs3_server::nfs3_types::xdr_codec::{Opaque, Unpack};
        use nfs3_server::stream::NfsStreamServer;

        let (mut client, stream) = tokio::io::duplex(1 << 20);
        let served = adapter.clone();
        let server = tokio::spawn(async move {
            let _ = NfsStreamServer::read_only(NfsAdapter(served))
                .serve(stream)
                .await;
        });
        let mnt = (
            mount::PROGRAM,
            mount::VERSION,
            mount::MOUNT_PROGRAM::MOUNTPROC3_MNT as u32,
        );
        let reply = rpc(&mut client, 1, mnt, &Opaque::borrowed(b"/")).await;
        let mount::mountres3::Ok(mounted) =
            mount::mountres3::unpack(&mut reply.as_slice()).unwrap().0
        else {
            panic!("mount refused");
        };
        let root = nfs3_server::nfs3_types::nfs3::nfs_fh3 {
            data: mounted.fhandle.0,
        };
        (client, server, root)
    }

    /// The NFS calls a client makes, answered by the real server loop.
    struct Wire {
        client: tokio::io::DuplexStream,
        xid: u32,
    }

    impl Wire {
        async fn call(
            &mut self,
            procedure: nfs3_server::nfs3_types::nfs3::NFS_PROGRAM,
            args: &impl nfs3_server::nfs3_types::xdr_codec::Pack,
        ) -> Vec<u8> {
            use nfs3_server::nfs3_types::nfs3;
            self.xid += 1;
            let program = (nfs3::PROGRAM, nfs3::VERSION, procedure as u32);
            rpc(&mut self.client, self.xid, program, args).await
        }

        async fn lookup(
            &mut self,
            dir: &nfs3_server::nfs3_types::nfs3::nfs_fh3,
            name: &str,
        ) -> Option<(nfs3_server::nfs3_types::nfs3::nfs_fh3, u64)> {
            use nfs3_server::nfs3_types::nfs3::{LOOKUP3args, LOOKUP3res, NFS_PROGRAM, diropargs3};
            use nfs3_server::nfs3_types::xdr_codec::Unpack;

            let args = LOOKUP3args {
                what: diropargs3 {
                    dir: dir.clone(),
                    name: name.as_bytes().into(),
                },
            };
            let reply = self.call(NFS_PROGRAM::NFSPROC3_LOOKUP, &args).await;
            match LOOKUP3res::unpack(&mut reply.as_slice()).unwrap().0 {
                LOOKUP3res::Ok(found) => {
                    let post_op_attr::Some(attributes) = found.obj_attributes else {
                        panic!("lookup of {name} came without attributes");
                    };
                    Some((found.object, attributes.fileid))
                }
                LOOKUP3res::Err((NFS3ERR_NOENT, _)) => None,
                LOOKUP3res::Err((status, _)) => panic!("lookup of {name}: {status:?}"),
            }
        }

        async fn getattr(&mut self, object: &nfs3_server::nfs3_types::nfs3::nfs_fh3) {
            use nfs3_server::nfs3_types::nfs3::{GETATTR3args, NFS_PROGRAM};
            let args = GETATTR3args {
                object: object.clone(),
            };
            self.call(NFS_PROGRAM::NFSPROC3_GETATTR, &args).await;
        }

        /// The whole of a file that one READ returns.
        async fn read(&mut self, file: &nfs3_server::nfs3_types::nfs3::nfs_fh3) -> Vec<u8> {
            use nfs3_server::nfs3_types::nfs3::{NFS_PROGRAM, READ3args, READ3res};
            use nfs3_server::nfs3_types::xdr_codec::Unpack;

            // A client asks for the size first, and the adapter answers READ with it.
            self.getattr(file).await;
            let args = READ3args {
                file: file.clone(),
                offset: 0,
                count: MAX_READ,
            };
            let reply = self.call(NFS_PROGRAM::NFSPROC3_READ, &args).await;
            let (READ3res::Ok(read), _) = READ3res::unpack(&mut reply.as_slice()).unwrap() else {
                panic!("read failed");
            };
            assert!(read.eof);
            read.data.0.as_ref().to_vec()
        }

        /// The names of a directory after `cookie`, with their file ids and cookies.
        async fn readdir(
            &mut self,
            dir: &nfs3_server::nfs3_types::nfs3::nfs_fh3,
            cookie: u64,
        ) -> Vec<(String, u64, u64)> {
            use nfs3_server::nfs3_types::nfs3::{
                NFS_PROGRAM, READDIRPLUS3args, READDIRPLUS3res, cookieverf3,
            };
            use nfs3_server::nfs3_types::xdr_codec::Unpack;

            let args = READDIRPLUS3args {
                dir: dir.clone(),
                cookie,
                cookieverf: cookieverf3([0; 8]),
                dircount: 4096,
                maxcount: 65536,
            };
            let reply = self.call(NFS_PROGRAM::NFSPROC3_READDIRPLUS, &args).await;
            let (READDIRPLUS3res::Ok(listing), _) =
                READDIRPLUS3res::unpack(&mut reply.as_slice()).unwrap()
            else {
                panic!("readdirplus failed");
            };
            assert!(listing.reply.eof);
            listing
                .reply
                .entries
                .into_inner()
                .into_iter()
                .map(|entry| {
                    let name = String::from_utf8(entry.name.0.as_ref().to_vec()).unwrap();
                    (name, entry.fileid, entry.cookie)
                })
                .filter(|(name, ..)| name != "." && name != "..")
                .collect()
        }
    }

    /// A server that failed at mount and recovers later appears under the file ids the client
    /// already holds, through the same server loop a mount uses, and the retry sends no call.
    #[tokio::test]
    async fn a_recovered_server_appears_under_the_file_ids_a_client_holds() {
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("release");
        let log = dir.path().join("log");
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        // Every start fails until the client has checked the initial catalog.
        let script = r#"[ -e "$2" ] || exit 1; exec python3 "$1" --modern --request-log "$3""#;
        let args: Vec<std::ffi::OsString> = [
            "/mount".as_ref(),
            "--server".as_ref(),
            "good".as_ref(),
            "stdio://".as_ref(),
            "--command".as_ref(),
            "python3".as_ref(),
            fixture.as_os_str(),
            "--modern".as_ref(),
            "--server".as_ref(),
            "flaky".as_ref(),
            "stdio://".as_ref(),
            "--command".as_ref(),
            "sh".as_ref(),
            "-c".as_ref(),
            script.as_ref(),
            "sh".as_ref(),
            fixture.as_os_str(),
            release.as_os_str(),
            log.as_os_str(),
        ]
        .map(std::ffi::OsString::from)
        .into();
        let (_, servers, timeout, _) = oxmcp_vfs::parse_mount(&args).unwrap();
        let options = crate::macos::mount_options("oxmcp-tool".into(), timeout);
        let (vfs, sessions) = Vfs::connect(servers, options, None).await.unwrap();
        let adapter = Arc::new(Adapter::new(vfs, None).unwrap());
        let (client, server, root) = serve(&adapter).await;
        let mut wire = Wire { client, xid: 1 };

        let (flaky, flaky_id) = wire.lookup(&root, "flaky").await.unwrap();
        let (_, status_id) = wire.lookup(&root, "status").await.unwrap();
        let (search, search_id) = wire.lookup(&root, "search").await.unwrap();
        let script = wire.read(&search).await;
        assert!(!String::from_utf8_lossy(&script).contains("flaky:do_stuff"));
        let (_, good_id) = wire.lookup(&root, "good").await.unwrap();
        let (merged, merged_id) = wire.lookup(&root, "tools").await.unwrap();
        assert!(wire.readdir(&flaky, 0).await.is_empty());
        let before = wire.readdir(&merged, 0).await;
        assert!(before.iter().any(|entry| entry.0 == "do_stuff"));
        let last_cookie = before.last().unwrap().2;
        let listed = wire.readdir(&root, 0).await;

        std::fs::write(&release, b"").unwrap();
        // The first access to the failed server's directory brings its retry forward.
        wire.getattr(&flaky).await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while wire.lookup(&flaky, "tools").await.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the failed server must recover");
        let script = wire.read(&search).await;
        assert!(String::from_utf8_lossy(&script).contains("flaky:do_stuff"));

        for (name, id) in [
            ("flaky", flaky_id),
            ("status", status_id),
            ("search", search_id),
            ("good", good_id),
            ("tools", merged_id),
        ] {
            assert_eq!(wire.lookup(&root, name).await.unwrap().1, id, "{name}");
        }
        let after = wire.readdir(&root, 0).await;
        assert_eq!(
            after
                .iter()
                .map(|(name, id, _)| (name.as_str(), *id))
                .collect::<Vec<_>>(),
            listed
                .iter()
                .map(|(name, id, _)| (name.as_str(), *id))
                .collect::<Vec<_>>()
        );
        let (own_tools, _) = wire.lookup(&flaky, "tools").await.unwrap();
        let (_, own_tool_id) = wire.lookup(&own_tools, "do_stuff").await.unwrap();
        assert!(own_tool_id > merged_id.max(flaky_id));

        // The name the first server holds keeps its id; the newcomer is listed after it, and the
        // cookie of the last entry the client saw resumes with the newcomer alone.
        let all = wire.readdir(&merged, 0).await;
        assert_eq!(all[..before.len()], before);
        let added = &all[before.len()..];
        let prefixed: Vec<_> = before
            .iter()
            .map(|(name, ..)| format!("flaky:{name}"))
            .collect();
        assert_eq!(
            added
                .iter()
                .map(|entry| entry.0.clone())
                .collect::<Vec<_>>(),
            prefixed
        );
        assert_eq!(wire.readdir(&merged, last_cookie).await, added);
        let (_, merged_tool_id) = wire.lookup(&merged, "flaky:do_stuff").await.unwrap();
        assert!(added.iter().any(|entry| entry.1 == merged_tool_id));
        assert_ne!(merged_tool_id, own_tool_id);

        let sent = std::fs::read_to_string(&log).unwrap();
        assert!(!sent.lines().any(|method| method == "tools/call"), "{sent}");
        server.abort();
        adapter.shutdown();
        sessions.shutdown().await.unwrap();
    }

    fn auth(uid: u32) -> auth_unix {
        auth_unix {
            uid,
            ..auth_unix::default()
        }
    }

    async fn adapter_with_share(extra: &[&str]) -> (Arc<Adapter>, oxmcp_vfs::Sessions) {
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let mut args = extra
            .iter()
            .map(std::ffi::OsString::from)
            .chain([
                "/mount".into(),
                "--server".into(),
                "fixture".into(),
                "stdio://".into(),
                "--command".into(),
                "python3".into(),
            ])
            .collect::<Vec<_>>();
        args.push(fixture.into());
        let (_, servers, _, share_users) = oxmcp_vfs::parse_mount(&args).unwrap();
        let (vfs, sessions) =
            Vfs::connect(servers, oxmcp_vfs::MountOptions::posix("oxmcp-tool"), None)
                .await
                .unwrap();
        (Arc::new(Adapter::new(vfs, share_users).unwrap()), sessions)
    }

    async fn run_call(
        adapter: &Adapter,
        tool: u64,
        nonce: u128,
        arguments: &[u8],
        run: &[u8],
    ) -> (u64, u64, Vec<u8>) {
        let name = OpenName { tool, nonce }.encode();
        let call = adapter
            .lookup_id(DIRECTORY_ID, name.as_bytes())
            .await
            .unwrap();
        let input = Command::Input(0, arguments.to_vec()).encode();
        assert_eq!(
            adapter.lookup_id(call, input.as_bytes()).await.unwrap(),
            ACK_ID
        );
        assert_eq!(adapter.lookup_id(call, run).await.unwrap(), ACK_ID);
        assert_eq!(adapter.lookup_id(call, b"wait.0").await.unwrap(), ACK_ID);
        let result = adapter.lookup_id(call, b"result").await.unwrap();
        let (_, bytes, _) = adapter.read_id(result, 0, 8192).await.unwrap();
        (call, result, bytes)
    }

    fn user_uid(name: &str) -> u32 {
        let output = std::process::Command::new("/usr/bin/id")
            .args(["-u", name])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    /// MOUNT and ACCESS go through the real dispatcher: a call session that MOUNT opens belongs
    /// to the caller, and ACCESS refuses another user's session instead of granting rights.
    #[tokio::test]
    async fn mount_and_access_apply_the_callers_identity() {
        use nfs3_server::nfs3_types::mount;
        use nfs3_server::nfs3_types::nfs3::{
            self, ACCESS3_READ, ACCESS3args, ACCESS3res, NFS_PROGRAM, nfs_fh3,
        };
        use nfs3_server::nfs3_types::xdr_codec::Unpack;
        use nfs3_server::stream::NfsStreamServer;

        let first = user_uid("daemon");
        let second = user_uid("nobody");
        let (adapter, sessions) = adapter_with_share(&[
            "--share-user",
            &first.to_string(),
            "--share-user",
            &second.to_string(),
        ])
        .await;
        let server = adapter.lookup_id(ROOT, b"fixture").await.unwrap();
        let tools = adapter.lookup_id(server, b"tools").await.unwrap();
        let tool = adapter.lookup_id(tools, b"do_stuff").await.unwrap();
        let name = OpenName { tool, nonce: 1 }.encode();
        let (mut client, stream) = tokio::io::duplex(1 << 20);
        let served = adapter.clone();
        let nfs_server = tokio::spawn(async move {
            let _ = NfsStreamServer::read_only(NfsAdapter(served))
                .serve(stream)
                .await;
        });

        let mnt = (
            mount::PROGRAM,
            mount::VERSION,
            mount::MOUNT_PROGRAM::MOUNTPROC3_MNT as u32,
        );
        let path = format!("/{DIRECTORY}/{name}");
        let reply = rpc_as(
            &mut client,
            1,
            mnt,
            &Opaque::borrowed(path.as_bytes()),
            first,
        )
        .await;
        let mount::mountres3::Ok(mounted) =
            mount::mountres3::unpack(&mut reply.as_slice()).unwrap().0
        else {
            panic!("mount refused");
        };
        let call = nfs_fh3 {
            data: mounted.fhandle.0,
        };

        let args = ACCESS3args {
            object: call,
            access: ACCESS3_READ,
        };
        let program = (
            nfs3::PROGRAM,
            nfs3::VERSION,
            NFS_PROGRAM::NFSPROC3_ACCESS as u32,
        );
        let reply = rpc_as(&mut client, 2, program, &args, first).await;
        let (ACCESS3res::Ok(granted), _) = ACCESS3res::unpack(&mut reply.as_slice()).unwrap()
        else {
            panic!("the user that mounted the call was refused");
        };
        assert_eq!(granted.access, ACCESS3_READ);
        let reply = rpc_as(&mut client, 3, program, &args, second).await;
        let (ACCESS3res::Err((status, _)), _) = ACCESS3res::unpack(&mut reply.as_slice()).unwrap()
        else {
            panic!("another user's call was granted access");
        };
        assert_eq!(status, nfsstat3::NFS3ERR_ACCES);

        nfs_server.abort();
        adapter.shutdown();
        sessions.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn mount_sharing_controls_access_and_tool_policy_identity() {
        use nfs3_server::vfs::NfsReadFileSystem;
        use std::os::unix::fs::PermissionsExt;

        let uid = user_uid;
        // SAFETY: geteuid takes no arguments.
        let owner = unsafe { libc::geteuid() };
        let first = uid("daemon");
        let second = uid("nobody");
        let stranger = owner.wrapping_add(1000);
        let policy_dir = tempfile::tempdir().unwrap();
        let policy = policy_dir.path().join("policy");
        std::fs::write(&policy, "#!/bin/sh\ncat > \"$0.input\"\n").unwrap();
        std::fs::set_permissions(&policy, std::fs::Permissions::from_mode(0o700)).unwrap();

        let (adapter, sessions) = adapter_with_share(&[
            "--policy-command",
            policy.to_str().unwrap(),
            "--share-user",
            "daemon",
            "--share-user",
            &second.to_string(),
        ])
        .await;
        let nfs = NfsAdapter(adapter.clone());
        assert!(nfs.authorize(Some(&auth(owner))));
        assert!(nfs.authorize(Some(&auth(0))));
        assert!(!nfs.authorize(Some(&auth(stranger))));
        assert!(!nfs.authorize(None));
        let mut previous: Option<(u64, u64)> = None;
        for (user, uid) in [("daemon", first), ("nobody", second)] {
            let credential = auth(uid);
            assert!(nfs.authorize(Some(&credential)), "uid {uid}");
            let handle = nfs
                .scope_request(&credential, async {
                    let server = adapter.lookup_id(ROOT, b"fixture").await.unwrap();
                    let tools = adapter.lookup_id(server, b"tools").await.unwrap();
                    let tool = adapter.lookup_id(tools, b"do_stuff").await.unwrap();
                    let attrs = nfs.getattr(&tool.into()).await.unwrap();
                    assert_eq!(attrs.mode, 0o500);
                    assert_eq!(attrs.uid, owner);
                    let (_, script, _) = adapter.read_id(tool, 0, 8192).await.unwrap();
                    assert!(script.starts_with(b"#!"));

                    if let Some((call, result)) = previous {
                        assert_eq!(
                            adapter.lookup_id(call, b"run.1").await.unwrap_err(),
                            nfsstat3::NFS3ERR_ACCES
                        );
                        assert_eq!(
                            nfs.getattr(&result.into()).await.unwrap_err(),
                            nfsstat3::NFS3ERR_ACCES
                        );
                        assert_eq!(
                            adapter.read_id(result, 0, 8192).await.unwrap_err(),
                            nfsstat3::NFS3ERR_ACCES
                        );
                    }
                    let echo = br#"{"foo":1}"#;
                    let (_, _, bytes) = run_call(&adapter, tool, 1, echo, b"run.1").await;
                    assert!(bytes.ends_with(echo), "{bytes:?}");
                    let format = adapter.lookup_id(tools, b"result_format").await.unwrap();
                    let image = br#"{"value":"image_large"}"#;
                    let (_, _, bytes) = run_call(&adapter, format, 2, image, b"run.1").await;
                    assert_eq!(bytes[..4], oxmcp_ioctl::RUN_SUCCEEDED.to_le_bytes());
                    let (call, result, bytes) =
                        run_call(&adapter, format, 3, image, b"runx.1").await;
                    assert_eq!(bytes[..4], oxmcp_ioctl::RUN_CONTENT.to_le_bytes());
                    (call, result)
                })
                .await;
            previous = Some(handle);

            let input = std::fs::read(policy.with_extension("input")).unwrap();
            let event: serde_json::Value = serde_json::from_slice(&input).unwrap();
            assert_eq!(event["uid"], uid);
            assert_eq!(event["user"], user);
        }
        adapter.shutdown();
        sessions.shutdown().await.unwrap();

        let (adapter, sessions) = adapter_with_share(&[]).await;
        let nfs = NfsAdapter(adapter.clone());
        assert!(nfs.authorize(Some(&auth(owner))));
        assert!(!nfs.authorize(Some(&auth(first))));
        adapter.shutdown();
        sessions.shutdown().await.unwrap();
    }

    fn pending(start: Instant) -> SlotState<u32> {
        SlotState {
            result: None,
            used: start,
            retry_until: start,
            deadline: start + FETCH_WINDOW,
            disclosed: None,
        }
    }

    fn adopt_sent(state: &mut SlotState<u32>, now: Instant, read: bool) -> SnapshotReply<u32> {
        let reply = state.adopt(now, read).unwrap().unwrap();
        if reply.attributes {
            state.finish_disclosure(&reply.snapshot, now, true);
        }
        reply
    }

    #[test]
    fn successful_retry_keeps_protection_and_discloses_zero_size() {
        let start = Instant::now();
        let mut state = pending(start);
        assert_eq!(state.listing_snapshot(start), None);
        state.defer(start + HOLD);
        assert_eq!(state.listing_snapshot(start + HOLD), None);
        let fetched = start + Duration::from_secs(4);
        state.complete(fetched, Ok(Arc::new(0)));
        assert_eq!(*adopt_sent(&mut state, fetched, false).snapshot, 0);
        let listed = start + Duration::from_secs(7);
        let snapshot = state.listing_snapshot(listed).unwrap();
        assert_eq!(*snapshot, 0);
        state.finish_disclosure(&snapshot, listed, true);
        assert_eq!(state.listing_snapshot(start + HOLD + RETRY_GRACE), None);
    }

    #[test]
    fn getattr_waits_for_the_disclosed_size_before_adopting_a_refresh() {
        let start = Instant::now();
        let mut state = pending(start);
        state.complete(start, Ok(Arc::new(60)));
        assert_eq!(*adopt_sent(&mut state, start, false).snapshot, 60);
        let until = start + DISCLOSED_SIZE_HOLD;
        let fetched = start + Duration::from_millis(1100);
        state.complete(fetched, Ok(Arc::new(3)));
        assert!(state.adopt(fetched, false).is_none());
        assert_eq!(*state.adopt(fetched, true).unwrap().unwrap().snapshot, 60);
        assert!(state.reusable(until + SNAPSHOT_IDLE - Duration::from_millis(1)));
        assert_eq!(*adopt_sent(&mut state, until, false).snapshot, 3);
        let read = adopt_sent(&mut state, until, true);
        assert_eq!(*read.snapshot, 3);
        assert!(read.attributes);
    }

    #[test]
    fn reads_renew_the_hold_only_while_the_disclosed_snapshot_is_current() {
        let start = Instant::now();
        let mut state = pending(start);
        state.complete(start, Ok(Arc::new(60)));
        adopt_sent(&mut state, start, false);
        let reading = start + Duration::from_millis(250);
        assert!(adopt_sent(&mut state, reading, true).attributes);
        let until = reading + DISCLOSED_SIZE_HOLD;
        let later = reading + Duration::from_millis(1500);
        state.result = None;
        let inflight = state.adopt(later, true).unwrap().unwrap();
        assert_eq!(*inflight.snapshot, 60);
        assert!(!inflight.attributes);
        state.complete(later, Ok(Arc::new(3)));
        let superseded = state.adopt(later, true).unwrap().unwrap();
        assert_eq!(*superseded.snapshot, 60);
        assert!(!superseded.attributes);
        assert_eq!(state.held(later).unwrap().until, until);
        assert_eq!(state.held(later).unwrap().pending, 0);
        assert_eq!(*adopt_sent(&mut state, until, true).snapshot, 3);
    }

    #[test]
    fn listings_require_a_current_reusable_snapshot() {
        let start = Instant::now();
        let mut state = pending(start);
        state.complete(start, Ok(Arc::new(0)));
        let snapshot = state.listing_snapshot(start).unwrap();
        assert_eq!(*snapshot, 0);
        state.finish_disclosure(&snapshot, start, true);
        let later = start + SNAPSHOT_IDLE;
        assert_eq!(state.listing_snapshot(later), None);
        state.result = None;
        assert_eq!(state.listing_snapshot(later), None);
        state.complete(later, Ok(Arc::new(3)));
        assert_eq!(state.listing_snapshot(later), None);
        assert_eq!(
            state.listing_snapshot(start + DISCLOSED_SIZE_HOLD),
            Some(Arc::new(3))
        );
    }

    #[test]
    fn getattr_waits_for_the_disclosed_size_before_returning_a_fetch_error() {
        let start = Instant::now();
        let mut state = pending(start);
        state.complete(start, Ok(Arc::new(60)));
        adopt_sent(&mut state, start, false);
        let fetched = start + SNAPSHOT_IDLE;
        state.complete(fetched, Err(NFS3ERR_IO));
        assert!(state.adopt(fetched, false).is_none());
        assert!(matches!(
            state.adopt(start + DISCLOSED_SIZE_HOLD, false),
            Some(Err(NFS3ERR_IO))
        ));
    }

    #[test]
    fn delayed_reply_starts_the_hold_when_sent() {
        let start = Instant::now();
        let mut state = pending(start);
        state.complete(start, Ok(Arc::new(60)));
        let reply = state.adopt(start, false).unwrap().unwrap();
        let sent = start + Duration::from_millis(2100);
        state.complete(start + SNAPSHOT_IDLE, Ok(Arc::new(3)));
        assert!(state.adopt(sent, false).is_none());
        assert_eq!(*state.adopt(sent, true).unwrap().unwrap().snapshot, 60);

        state.finish_disclosure(&reply.snapshot, sent, true);
        let until = sent + DISCLOSED_SIZE_HOLD;
        assert!(
            state
                .adopt(until - Duration::from_millis(1), false)
                .is_none()
        );
        assert!(state.reusable(until));
        assert_eq!(*adopt_sent(&mut state, until, false).snapshot, 3);
    }

    #[test]
    fn dropped_replies_release_the_pending_hold_without_renewing_it() {
        let start = Instant::now();
        let mut state = pending(start);
        state.complete(start, Ok(Arc::new(60)));
        let first = state.adopt(start, false).unwrap().unwrap();
        let second = state.adopt(start, true).unwrap().unwrap();
        let now = start + DISCLOSED_SIZE_HOLD;
        state.complete(now, Ok(Arc::new(3)));

        state.finish_disclosure(&first.snapshot, now, false);
        assert!(state.adopt(now, false).is_none());
        state.finish_disclosure(&second.snapshot, now, false);
        assert_eq!(*adopt_sent(&mut state, now, false).snapshot, 3);
    }

    #[test]
    fn a_delivered_error_only_survives_the_idle_window() {
        let start = Instant::now();
        let mut state = pending(start);
        state.defer(start + HOLD);
        let now = start + Duration::from_secs(8);
        state.used = now - SNAPSHOT_IDLE;
        state.result = Some(Err(NFS3ERR_IO));
        assert_eq!(state.listing_snapshot(now), None);
        assert!(matches!(state.adopt(now, false), Some(Err(NFS3ERR_IO))));
        assert!(state.retain(now));
        assert!(!state.retain(now + SNAPSHOT_IDLE));
    }

    #[tokio::test]
    async fn queue_rejects_overflow_and_starts_queued_work_when_a_slot_frees() {
        let queue = FetchQueue::new(1, 1);
        let deadline = Instant::now() + Duration::from_secs(5);
        let (started, running) = oneshot::channel();
        let (release, held) = oneshot::channel();
        let first = tokio::spawn(
            queue
                .submit(deadline, async {
                    started.send(()).unwrap();
                    held.await.unwrap();
                    Ok(())
                })
                .unwrap(),
        );
        running.await.unwrap();
        let second = queue.submit(deadline, async { Ok(7) }).unwrap();
        assert!(matches!(
            queue.submit(deadline, async { Ok(()) }),
            Err(NFS3ERR_JUKEBOX)
        ));
        assert!(matches!(
            queue.submit(Instant::now(), async { Ok(()) }),
            Err(NFS3ERR_IO)
        ));
        let second = tokio::spawn(second);
        assert!(!second.is_finished());
        release.send(()).unwrap();
        assert!(first.await.unwrap().is_ok());
        assert_eq!(second.await.unwrap().ok(), Some(7));
        queue.admitted.close();
        assert!(matches!(
            queue.submit(deadline, async { Ok(()) }),
            Err(NFS3ERR_IO)
        ));
    }

    #[tokio::test]
    async fn queue_wait_and_fetch_share_the_initial_deadline() {
        let queue = FetchQueue::new(1, 1);
        let (started, running) = oneshot::channel();
        let first = tokio::spawn(
            queue
                .submit(Instant::now() + Duration::from_secs(5), async {
                    started.send(()).unwrap();
                    std::future::pending::<Result<(), nfsstat3>>().await
                })
                .unwrap(),
        );
        running.await.unwrap();
        let deadline = Instant::now() + Duration::from_millis(10);
        let queued = queue
            .submit(deadline, async {
                panic!("expired work must not reach the server");
            })
            .unwrap();
        let queued: Result<(), _> = queued.await;
        assert!(matches!(queued, Err(NFS3ERR_IO)));
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let deadline = Instant::now() + Duration::from_millis(10);
        let running = queue
            .submit(deadline, std::future::pending::<Result<(), _>>())
            .unwrap();
        assert!(matches!(running.await, Err(NFS3ERR_IO)));
    }
}
