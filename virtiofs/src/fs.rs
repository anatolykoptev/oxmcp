// Modified in OxMCP.
use std::ffi::{CStr, OsStr};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use fuse_backend_rs::abi::fuse_abi::{InHeader, OpenOut, stat64};
use fuse_backend_rs::api::filesystem::{
    Context, DirEntry, Entry, FileSystem, GetxattrReply, ListxattrReply, OpenOptions,
    ZeroCopyWriter,
};
use oxmcp_ioctl::{Ioctls, errno, listxattr};
use oxmcp_vfs::{Attr, FileKind, FsError, Vfs, View};
use tokio::runtime::Handle;

const TTL: Duration = Duration::from_secs(1);
const IOCTL_BYTES: usize = 64 * 1024 * 1024;

fn io_error(error: FsError) -> io::Error {
    io::Error::from_raw_os_error(errno(error))
}

pub(crate) struct GuestFs {
    pub(crate) vfs: Arc<Vfs>,
    pub(crate) runtime: Handle,
    pub(crate) ioctls: Ioctls,
    pub(crate) epoch: Mutex<u64>,
    uid: u32,
    gid: u32,
}

fn check_xattr(bytes: &[u8], size: u32) -> io::Result<u32> {
    let len = bytes.len();
    if len > 65_536 {
        return Err(io::Error::from_raw_os_error(libc::E2BIG));
    }
    if size != 0 && (size as usize) < len {
        return Err(io::Error::from_raw_os_error(libc::ERANGE));
    }
    Ok(len as u32)
}

impl GuestFs {
    pub(crate) fn new(vfs: Arc<Vfs>, runtime: Handle, uid: u32, gid: u32) -> Self {
        Self {
            vfs,
            runtime,
            ioctls: Ioctls::with_byte_limit(IOCTL_BYTES),
            epoch: Mutex::default(),
            uid,
            gid,
        }
    }

    fn stat(&self, attr: Attr) -> stat64 {
        let timestamp = attr
            .timestamp
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let modified = attr.modified.duration_since(UNIX_EPOCH).unwrap_or_default();
        // SAFETY: stat64 is a C struct with only integer fields.
        let mut stat: stat64 = unsafe { std::mem::zeroed() };
        stat.st_ino = attr.ino;
        stat.st_size = attr.size.min(i64::MAX as u64) as i64;
        stat.st_blocks = attr.size.div_ceil(512) as i64;
        stat.st_blksize = 4096;
        stat.st_mode = u32::from(attr.perm)
            | match attr.kind {
                FileKind::Directory => libc::S_IFDIR,
                FileKind::File => libc::S_IFREG,
            };
        // Linux uses different widths for st_nlink across architectures.
        stat.st_nlink = attr.nlink as _;
        stat.st_uid = self.uid;
        stat.st_gid = self.gid;
        stat.st_atime = timestamp.as_secs() as _;
        stat.st_mtime = modified.as_secs() as _;
        stat.st_ctime = stat.st_mtime;
        stat.st_atime_nsec = timestamp.subsec_nanos().into();
        stat.st_mtime_nsec = modified.subsec_nanos().into();
        stat.st_ctime_nsec = stat.st_mtime_nsec;
        stat
    }

    pub(crate) fn check_open(&self, view: &View, header: &InHeader, flags: u32) -> Result<(), i32> {
        if flags & (libc::O_ACCMODE | libc::O_TRUNC) as u32 != libc::O_RDONLY as u32 {
            return Err(libc::EROFS);
        }
        self.checked_attr(
            view,
            &Context::from(header),
            header.nodeid,
            libc::R_OK as u32,
        )
        .map(drop)
        .map_err(|error| error.raw_os_error().unwrap_or(libc::EIO))
    }

    fn checked_attr(&self, view: &View, ctx: &Context, inode: u64, mask: u32) -> io::Result<Attr> {
        let attr = self.vfs.attr(view, inode, None).map_err(io_error)?;
        if mask & libc::W_OK as u32 != 0 {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        let bits = u32::from(attr.perm);
        let permitted = if ctx.uid == 0 {
            let executable = attr.kind == FileKind::Directory || bits & 0o111 != 0;
            libc::R_OK as u32 | u32::from(executable)
        } else if ctx.uid == self.uid {
            (bits >> 6) & 7
        } else if ctx.gid == self.gid {
            (bits >> 3) & 7
        } else {
            bits & 7
        };
        if mask & !permitted != 0 {
            return Err(io::Error::from_raw_os_error(libc::EACCES));
        }
        Ok(attr)
    }

    fn directory_view(
        &self,
        ctx: &Context,
        inode: u64,
        mask: u32,
        name: Option<&[u8]>,
    ) -> io::Result<Arc<View>> {
        let view = self.vfs.view();
        self.checked_attr(&view, ctx, inode, mask)?;
        // Guest mounts reject lazy start, so a refresh never needs a discovery waiter.
        drop(self.vfs.request_catalog(inode, name, Some(&view)));
        Ok(view)
    }

    pub(crate) async fn open_file(&self, view: &View, inode: u64) -> Result<OpenOut, i32> {
        let open = self.vfs.open(view, inode).await.map_err(errno)?;
        let flags = if open.immutable {
            OpenOptions::KEEP_CACHE
        } else {
            OpenOptions::DIRECT_IO
        };
        Ok(OpenOut {
            fh: open.fh,
            open_flags: flags.bits(),
            ..Default::default()
        })
    }
}

impl FileSystem for GuestFs {
    type Inode = u64;
    type Handle = u64;

    fn destroy(&self) {
        let mut epoch = self.epoch.lock().unwrap();
        *epoch += 1;
        self.ioctls.clear(&self.vfs);
    }

    fn lookup(&self, ctx: &Context, parent: u64, name: &CStr) -> io::Result<Entry> {
        let view = self.directory_view(ctx, parent, libc::X_OK as u32, Some(name.to_bytes()))?;
        let attr = self
            .vfs
            .lookup(&view, parent, OsStr::from_bytes(name.to_bytes()))
            .map_err(io_error)?;
        Ok(Entry {
            inode: attr.ino,
            attr: self.stat(attr),
            attr_timeout: TTL,
            entry_timeout: TTL,
            ..Default::default()
        })
    }

    fn getattr(
        &self,
        _: &Context,
        inode: u64,
        handle: Option<u64>,
    ) -> io::Result<(stat64, Duration)> {
        let attr = self
            .vfs
            .attr(&self.vfs.view(), inode, handle)
            .map_err(io_error)?;
        Ok((self.stat(attr), TTL))
    }

    fn access(&self, ctx: &Context, inode: u64, mask: u32) -> io::Result<()> {
        self.checked_attr(&self.vfs.view(), ctx, inode, mask)
            .map(drop)
    }

    fn read(
        &self,
        _: &Context,
        inode: u64,
        handle: u64,
        writer: &mut dyn ZeroCopyWriter,
        size: u32,
        offset: u64,
        _: Option<u64>,
        _: u32,
    ) -> io::Result<usize> {
        let bytes = self
            .vfs
            .read(&self.vfs.view(), inode, handle, offset, size)
            .map_err(io_error)?;
        writer.write_all(bytes.as_ref())?;
        Ok(bytes.as_ref().len())
    }

    fn release(
        &self,
        _: &Context,
        inode: u64,
        _: u32,
        handle: u64,
        _: bool,
        _: bool,
        _: Option<u64>,
    ) -> io::Result<()> {
        self.ioctls.release(&self.vfs, inode, handle);
        Ok(())
    }

    fn opendir(&self, ctx: &Context, inode: u64, _: u32) -> io::Result<(Option<u64>, OpenOptions)> {
        let attr = self.checked_attr(&self.vfs.view(), ctx, inode, libc::R_OK as u32)?;
        if attr.kind != FileKind::Directory {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        Ok((None, OpenOptions::empty()))
    }

    fn releasedir(&self, _: &Context, _: u64, _: u32, _: u64) -> io::Result<()> {
        Ok(())
    }

    fn readdir(
        &self,
        ctx: &Context,
        inode: u64,
        _: u64,
        _: u32,
        offset: u64,
        add: &mut dyn FnMut(DirEntry<'_>) -> io::Result<usize>,
    ) -> io::Result<()> {
        let view = self.directory_view(ctx, inode, libc::R_OK as u32, None)?;
        let offset =
            usize::try_from(offset).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        let entries = view.readdir(inode, offset).map_err(io_error)?;
        for entry in entries {
            let kind = match entry.kind {
                FileKind::Directory => libc::DT_DIR,
                FileKind::File => libc::DT_REG,
            };
            if add(DirEntry {
                ino: entry.ino,
                offset: entry.next_offset as u64,
                type_: kind.into(),
                name: entry.name.as_bytes(),
            })? == 0
            {
                break;
            }
        }
        Ok(())
    }

    fn getxattr(
        &self,
        _: &Context,
        inode: u64,
        name: &CStr,
        size: u32,
    ) -> io::Result<GetxattrReply> {
        let view = self.vfs.view();
        let bytes = self
            .vfs
            .getxattr(&view, inode, OsStr::from_bytes(name.to_bytes()))
            .map_err(io_error)?;
        let len = check_xattr(&bytes, size)?;
        Ok(if size == 0 {
            GetxattrReply::Count(len)
        } else {
            GetxattrReply::Value(bytes.into_owned())
        })
    }

    fn listxattr(&self, _: &Context, inode: u64, size: u32) -> io::Result<ListxattrReply> {
        let bytes =
            listxattr(&self.vfs, &self.vfs.view(), inode).map_err(io::Error::from_raw_os_error)?;
        let len = check_xattr(&bytes, size)?;
        Ok(if size == 0 {
            ListxattrReply::Count(len)
        } else {
            ListxattrReply::Names(bytes)
        })
    }
}
