// Modified in OxMCP.
use std::ffi::OsStr;
use std::sync::Arc;
use std::time::Duration;

use fuser::{
    FileAttr, FileType, Filesystem, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyIoctl, ReplyOpen, ReplyXattr, Request,
};
use oxmcp_ioctl::{Ioctls, Prepared, errno, listxattr};
use oxmcp_vfs::{Attr, FileKind, Vfs};
use tokio::runtime::Handle;

const TTL: Duration = Duration::from_secs(1);

pub(crate) struct Mount {
    vfs: Arc<Vfs>,
    ioctls: Ioctls,
    runtime: Handle,
    uid: u32,
    gid: u32,
}

fn file_type(kind: FileKind) -> FileType {
    match kind {
        FileKind::Directory => FileType::Directory,
        FileKind::File => FileType::RegularFile,
    }
}

impl Mount {
    pub(crate) fn new(vfs: Arc<Vfs>, runtime: Handle) -> Self {
        Self {
            vfs,
            ioctls: Ioctls::default(),
            runtime,
            uid: nix::unistd::geteuid().as_raw(),
            gid: nix::unistd::getegid().as_raw(),
        }
    }

    fn file_attr(attr: Attr, uid: u32, gid: u32) -> FileAttr {
        FileAttr {
            ino: attr.ino,
            size: attr.size,
            blocks: attr.size.div_ceil(512),
            atime: attr.timestamp,
            mtime: attr.modified,
            ctime: attr.modified,
            crtime: attr.timestamp,
            kind: file_type(attr.kind),
            perm: attr.perm,
            nlink: attr.nlink,
            uid,
            gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }
}

fn xattr(reply: ReplyXattr, size: u32, bytes: &[u8]) {
    if bytes.len() > 65_536 {
        reply.error(libc::E2BIG);
    } else if size == 0 {
        reply.size(bytes.len() as u32);
    } else if (size as usize) < bytes.len() {
        reply.error(libc::ERANGE);
    } else {
        reply.data(bytes);
    }
}

impl Filesystem for Mount {
    fn init(&mut self, _: &Request<'_>, config: &mut fuser::KernelConfig) -> Result<(), i32> {
        if self.vfs.lazy_start()
            && config
                .add_capabilities(fuser::consts::FUSE_PARALLEL_DIROPS)
                .is_err()
        {
            eprintln!("oxmcp: this kernel may queue directory lookups behind discovery");
        }
        Ok(())
    }

    fn lookup(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let (uid, gid) = (self.uid, self.gid);
        let lookup = move |vfs: &Vfs, name: &OsStr| match vfs.lookup(&vfs.view(), parent, name) {
            Ok(attr) => reply.entry(&TTL, &Self::file_attr(attr, uid, gid), 0),
            Err(error) => reply.error(errno(error)),
        };
        if let Some(wait) = self
            .vfs
            .request_catalog(parent, Some(name.as_encoded_bytes()), None)
        {
            let vfs = self.vfs.clone();
            let name = name.to_owned();
            self.runtime.spawn(async move {
                wait.await;
                lookup(&vfs, &name);
            });
        } else {
            lookup(&self.vfs, name);
        }
    }

    fn getattr(&mut self, _: &Request<'_>, ino: u64, fh: Option<u64>, reply: ReplyAttr) {
        match self.vfs.attr(&self.vfs.view(), ino, fh) {
            Ok(attr) => reply.attr(&TTL, &Self::file_attr(attr, self.uid, self.gid)),
            Err(error) => reply.error(errno(error)),
        }
    }

    fn readdir(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        _: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let Ok(offset) = usize::try_from(offset) else {
            return reply.error(libc::EINVAL);
        };
        let list = move |vfs: &Vfs| {
            let view = vfs.view();
            let entries = match view.readdir(ino, offset) {
                Ok(entries) => entries,
                Err(error) => return reply.error(errno(error)),
            };
            for entry in entries {
                if reply.add(
                    entry.ino,
                    entry.next_offset as i64,
                    file_type(entry.kind),
                    entry.name,
                ) {
                    break;
                }
            }
            reply.ok();
        };
        if let Some(wait) = self.vfs.request_catalog(ino, None, None) {
            let vfs = self.vfs.clone();
            self.runtime.spawn(async move {
                wait.await;
                list(&vfs);
            });
        } else {
            list(&self.vfs);
        }
    }

    fn open(&mut self, _: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        if flags & libc::O_ACCMODE != libc::O_RDONLY {
            return reply.error(libc::EROFS);
        }
        let vfs = self.vfs.clone();
        let view = vfs.view();
        self.runtime.spawn(async move {
            match vfs.open(&view, ino).await {
                Ok(opened) => {
                    let flags = if opened.immutable {
                        fuser::consts::FOPEN_KEEP_CACHE
                    } else {
                        fuser::consts::FOPEN_DIRECT_IO
                    };
                    reply.opened(opened.fh, flags);
                }
                Err(error) => reply.error(errno(error)),
            }
        });
    }

    fn read(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _: i32,
        _: Option<u64>,
        reply: ReplyData,
    ) {
        let Ok(offset) = u64::try_from(offset) else {
            return reply.error(libc::EINVAL);
        };
        match self.vfs.read(&self.vfs.view(), ino, fh, offset, size) {
            Ok(bytes) => {
                self.runtime
                    .spawn_blocking(move || reply.data(bytes.as_ref()));
            }
            Err(error) => reply.error(errno(error)),
        }
    }

    fn release(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        fh: u64,
        _: i32,
        _: Option<u64>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.ioctls.release(&self.vfs, ino, fh);
        reply.ok();
    }

    fn getxattr(&mut self, _: &Request<'_>, ino: u64, name: &OsStr, size: u32, reply: ReplyXattr) {
        let view = self.vfs.view();
        match self.vfs.getxattr(&view, ino, name) {
            Ok(bytes) => xattr(reply, size, bytes.as_ref()),
            Err(error) => reply.error(errno(error)),
        }
    }

    fn listxattr(&mut self, _: &Request<'_>, ino: u64, size: u32, reply: ReplyXattr) {
        match listxattr(&self.vfs, &self.vfs.view(), ino) {
            Ok(bytes) => xattr(reply, size, &bytes),
            Err(error) => reply.error(error),
        }
    }

    fn ioctl(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        fh: u64,
        _: u32,
        cmd: u32,
        input: &[u8],
        output: u32,
        reply: ReplyIoctl,
    ) {
        let view = self.vfs.view();
        match self
            .ioctls
            .prepare(&self.vfs, &view, ino, fh, cmd, input, output)
        {
            Ok(Prepared::Reply(bytes)) => reply.ioctl(0, &bytes),
            Ok(Prepared::Run(run)) => {
                let vfs = self.vfs.clone();
                self.runtime.spawn(async move {
                    match run.execute(&vfs, &view).await {
                        Ok(status) => reply.ioctl(status, &[]),
                        Err(error) => reply.error(error),
                    }
                });
            }
            Err(error) => reply.error(error),
        }
    }
}
