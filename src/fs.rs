use crate::cache::{Cache, Window};
use crate::drive::{Drive, Item, Listing, error, split, valid_name};
use anyhow::{Result, bail};
use fuser::*;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

const TTL: Duration = Duration::from_secs(1);
const DIRECT: FopenFlags = FopenFlags::FOPEN_DIRECT_IO;
const WRITER: FileHandle = FileHandle(1);

enum Contents {
    Ranged(Item, Window),
    Complete(File),
}

// We share one cached file among all readers and allow one writer per inode.
// FUSE supplies the inode on every call, so the handle only needs the access mode.
struct Live {
    contents: Contents,
    refs: usize,
    writer: bool,
    dirty: bool,
    failed: bool,
}

struct Node {
    ino: INodeNo,
    path: String,
    live: Mutex<Option<Live>>,
    listing: Mutex<Option<(Instant, Listing)>>,
}

#[derive(Default)]
struct Index {
    paths: HashMap<String, Arc<Node>>,
    nodes: Vec<Arc<Node>>,
}

impl Index {
    fn register(&mut self, path: String) -> Arc<Node> {
        self.paths
            .entry(path.clone())
            .or_insert_with(|| {
                let node = Arc::new(Node {
                    ino: INodeNo(self.nodes.len() as u64 + 1),
                    path,
                    live: Mutex::new(None),
                    listing: Mutex::new(None),
                });
                self.nodes.push(node.clone());
                node
            })
            .clone()
    }
}

pub struct Mount {
    drive: Box<dyn Drive>,
    cache: Cache,
    index: Mutex<Index>,
    write: bool,
    ttl: Duration,
    started: SystemTime,
}

impl Mount {
    pub fn new(drive: Box<dyn Drive>, cache: Cache, write: bool, ttl: Duration) -> Result<Self> {
        cache.bind(&*drive)?;
        cache.evict()?;
        event!(
            "mount prepared writable={write} metadata_ttl_s={}",
            ttl.as_secs()
        );
        let mut index = Index::default();
        index.register("/".into());
        Ok(Self {
            drive,
            cache,
            index: Mutex::new(index),
            write,
            ttl,
            started: SystemTime::now(),
        })
    }

    fn node(&self, ino: INodeNo) -> Result<Arc<Node>> {
        self.index
            .lock()
            .nodes
            .get(ino.0.wrapping_sub(1) as usize)
            .cloned()
            .ok_or_else(|| error(libc::ESTALE))
    }

    fn child(&self, parent: INodeNo, name: &OsStr) -> Result<Arc<Node>> {
        let name = name
            .to_str()
            .filter(|s| valid_name(s))
            .ok_or_else(|| error(libc::EINVAL))?;
        let dir = self.node(parent)?;
        let path = format!("{}/{name}", dir.path.trim_end_matches('/'));
        Ok(self.index.lock().register(path))
    }

    fn parent(&self, n: &Node) -> Arc<Node> {
        self.index.lock().register(split(&n.path).0.to_owned())
    }

    fn writable(&self) -> Result<()> {
        if !self.write {
            bail!(error(libc::EROFS));
        }
        Ok(())
    }

    fn with_listing<T>(&self, dir: &Node, f: impl FnOnce(&Listing) -> T) -> Result<T> {
        let mut cached = dir.listing.lock();
        if cached
            .as_ref()
            .is_none_or(|(when, _)| when.elapsed() >= self.ttl)
        {
            let items = self.drive.list(&dir.path)?;
            event!("directory refreshed entries={}", items.len());
            *cached = Some((Instant::now(), items));
        }
        Ok(f(&cached.as_ref().unwrap().1))
    }

    fn lookup_item(&self, n: &Node) -> Result<Option<Item>> {
        if n.path == "/" {
            return Ok(Some(Item {
                version: None,
                folder: true,
                size: 0,
                modified: self.started,
            }));
        }
        let (_, name) = split(&n.path);
        if let Some(item) = self.cache.unsynced(&n.path)? {
            return Ok(Some(item));
        }
        self.with_listing(&self.parent(n), |items| items.get(name).cloned())
    }

    fn attr(&self, n: &Node) -> Result<FileAttr> {
        let live = n.live.lock();
        let item = match live.as_ref().map(|l| &l.contents) {
            Some(Contents::Ranged(item, _)) => item.clone(),
            Some(Contents::Complete(file)) => Item::local(file)?,
            None => self.lookup_item(n)?.ok_or_else(|| error(libc::ENOENT))?,
        };
        let t = item.modified;
        Ok(FileAttr {
            ino: n.ino,
            size: item.size,
            blocks: item.size.div_ceil(512),
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind: if item.folder {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: (if item.folder { 0o500 } else { 0o400 }) | if self.write { 0o200 } else { 0 },
            nlink: if item.folder { 2 } else { 1 },
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            rdev: 0,
            blksize: 4096,
            flags: 0,
        })
    }

    fn begin(&self, n: &Node, flags: OpenFlags, create: bool) -> Result<FileHandle> {
        let truncate = flags.0 & libc::O_TRUNC != 0;
        let write = create || truncate || flags.0 & libc::O_ACCMODE != libc::O_RDONLY;
        if write {
            self.writable()?;
        }
        let mut guard = n.live.lock();
        if let Some(l) = guard.as_mut() {
            if create {
                bail!(error(libc::EEXIST));
            }
            if write && (l.writer || l.failed || self.cache.unsynced(&n.path)?.is_some()) {
                bail!(error(libc::EBUSY));
            }
            // An existing reader must see subsequent writes through the same file.
            // Keep its window intact if downloading the full version fails.
            if write && let Contents::Ranged(item, _) = &l.contents {
                let file = self
                    .cache
                    .acquire(&*self.drive, &n.path, Some(item), truncate, true)?;
                l.contents = Contents::Complete(file);
            }
        } else {
            let item = self.lookup_item(n)?;
            if create && item.is_some() {
                bail!(error(libc::EEXIST));
            }
            if !create && item.is_none() {
                bail!(error(libc::ENOENT));
            }
            if item.as_ref().is_some_and(|i| i.folder) {
                bail!(error(libc::EISDIR));
            }
            let contents = if write {
                Contents::Complete(self.cache.acquire(
                    &*self.drive,
                    &n.path,
                    item.as_ref(),
                    truncate,
                    true,
                )?)
            } else if let Some(file) = self.cache.cached(&n.path, item.as_ref(), false)? {
                Contents::Complete(file)
            } else {
                Contents::Ranged(item.ok_or_else(|| error(libc::ENOENT))?, Window::default())
            };
            *guard = Some(Live {
                contents,
                refs: 0,
                writer: false,
                dirty: create,
                failed: false,
            });
        }
        let live = guard.as_mut().unwrap();
        if truncate && let Err(e) = self.modify(n, live, |f| f.set_len(0)) {
            if live.refs == 0 {
                *guard = None;
                self.cache.release(&n.path)?;
            }
            return Err(e);
        }
        live.refs += 1;
        live.writer |= write;
        Ok(if write { WRITER } else { FileHandle(0) })
    }

    fn modify(
        &self,
        n: &Node,
        live: &mut Live,
        op: impl FnOnce(&File) -> io::Result<()>,
    ) -> Result<()> {
        self.writable()?;
        if live.failed {
            bail!(error(libc::EIO));
        }
        let Contents::Complete(file) = &live.contents else {
            bail!(error(libc::EBADF));
        };
        if !live.dirty {
            self.cache.start_edit(&n.path)?;
            live.dirty = true;
        }
        if let Err(err) = op(file) {
            live.failed = true;
            self.cache.interrupt(&n.path)?;
            return Err(err.into());
        }
        Ok(())
    }

    fn commit(&self, n: &Node, live: &mut Live) -> Result<()> {
        if live.failed {
            bail!(error(libc::EIO));
        }
        if live.dirty {
            self.cache.upload(&*self.drive, &n.path).inspect_err(|e| {
                live.failed = true;
                eprintln!("Saved unsynced edit for {:?}: {e:#}", n.path);
            })?;
            live.dirty = false;
            *self.parent(n).listing.lock() = None;
        }
        Ok(())
    }

    fn finish(&self, n: &Node, fh: FileHandle, release: bool) -> Result<()> {
        let mut guard = n.live.lock();
        let live = guard.as_mut().ok_or_else(|| error(libc::EBADF))?;
        let result = if fh == WRITER {
            self.commit(n, live)
        } else {
            Ok(())
        };
        if release {
            live.refs -= 1;
            if fh == WRITER {
                live.writer = false;
            }
            if live.refs == 0 {
                *guard = None;
                self.cache.release(&n.path)?;
            }
        }
        result
    }

    fn resize(&self, n: &Node, fh: Option<FileHandle>, size: u64) -> Result<()> {
        if fh.is_none() {
            let flags = libc::O_WRONLY | if size == 0 { libc::O_TRUNC } else { 0 };
            self.begin(n, OpenFlags(flags), false)?;
        } else if fh != Some(WRITER) {
            bail!(error(libc::EBADF));
        }
        let result = {
            let mut guard = n.live.lock();
            let live = guard.as_mut().ok_or_else(|| error(libc::EBADF))?;
            self.modify(n, live, |f| f.set_len(size))
        };
        if fh.is_none() {
            self.finish(n, WRITER, true)?;
        }
        result
    }
}

fn errno(err: anyhow::Error) -> Errno {
    if let Some(code) = err
        .downcast_ref::<io::Error>()
        .and_then(io::Error::raw_os_error)
    {
        if code != libc::ENOENT {
            event!("filesystem error errno={code}");
        }
        return io::Error::from_raw_os_error(code).into();
    }
    event!("filesystem error errno={}", libc::EIO);
    eprintln!("Filesystem error: {err:#}");
    Errno::EIO
}

fn empty(reply: ReplyEmpty, result: Result<()>) {
    match result {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(errno(e)),
    }
}

impl Filesystem for Mount {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> io::Result<()> {
        let _ = config.add_capabilities(InitFlags::FUSE_ATOMIC_O_TRUNC);
        Ok(())
    }

    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.child(parent, name).and_then(|n| self.attr(&n)) {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        match self.node(ino).and_then(|n| self.attr(&n)) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn setattr(
        &self,
        _: &Request,
        ino: INodeNo,
        changes: SetAttr,
        fh: Option<FileHandle>,
        _: bool,
        reply: ReplyAttr,
    ) {
        let result = self.node(ino).and_then(|n| {
            self.writable()?;
            if changes.mode.is_some() || changes.uid.is_some() || changes.gid.is_some() {
                bail!(error(libc::EOPNOTSUPP));
            }
            if let Some(size) = changes.size {
                self.resize(&n, fh, size)?;
            }
            self.attr(&n)
        });
        match result {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn readdir(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let result = self.node(ino).and_then(|n| {
            let mut items = self.with_listing(&n, Listing::clone)?;
            self.cache.overlay(&n.path, &mut items)?;
            if offset == 0 && reply.add(ino, 1, FileType::Directory, ".") {
                return Ok(());
            }
            if offset < 2 && reply.add(self.parent(&n).ino, 2, FileType::Directory, "..") {
                return Ok(());
            }
            for (i, (name, item)) in items
                .iter()
                .enumerate()
                .skip(offset.saturating_sub(2) as usize)
            {
                let kind = if item.folder {
                    FileType::Directory
                } else {
                    FileType::RegularFile
                };
                let child = self.child(ino, OsStr::new(name))?;
                if reply.add(child.ino, i as u64 + 3, kind, name) {
                    break;
                }
            }
            Ok(())
        });
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn open(&self, _: &Request, ino: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        match self.node(ino).and_then(|n| self.begin(&n, flags, false)) {
            Ok(fh) => reply.opened(fh, DIRECT),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn create(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        _: Mode,
        _: Mode,
        flags: OpenFlags,
        _: bool,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        let result = self.child(parent, name).and_then(|n| {
            let fh = self.begin(&n, flags, true)?;
            Ok((self.attr(&n)?, fh))
        });
        match result {
            Ok((attr, fh)) => reply.created(&TTL, &attr, Generation(0), fh, DIRECT),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn mkdir(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        _: Mode,
        _: Mode,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let result = self.child(parent, name).and_then(|n| {
            self.writable()?;
            if self.lookup_item(&n)?.is_some() {
                bail!(error(libc::EEXIST));
            }
            self.drive.mkdir(&n.path)?;
            *self.parent(&n).listing.lock() = None;
            self.attr(&n)
        });
        match result {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn read(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let mut buf = vec![0; size as usize];
        let result = self.node(ino).and_then(|n| {
            let mut guard = n.live.lock();
            let live = guard.as_mut().ok_or_else(|| error(libc::EBADF))?;
            match &mut live.contents {
                Contents::Complete(file) => Ok(file.read_at(&mut buf, offset)?),
                Contents::Ranged(item, window) => {
                    self.cache
                        .read_range(&*self.drive, &n.path, item, window, offset, &mut buf)
                }
            }
        });
        match result {
            Ok(count) => reply.data(&buf[..count]),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn write(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let result = self.node(ino).and_then(|n| {
            if fh != WRITER {
                bail!(error(libc::EBADF));
            }
            let mut guard = n.live.lock();
            let live = guard.as_mut().ok_or_else(|| error(libc::EBADF))?;
            self.modify(&n, live, |f| f.write_all_at(data, offset))
        });
        match result {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn flush(&self, _: &Request, ino: INodeNo, fh: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        empty(
            reply,
            self.node(ino).and_then(|n| self.finish(&n, fh, false)),
        );
    }

    fn fsync(&self, _: &Request, ino: INodeNo, fh: FileHandle, _: bool, reply: ReplyEmpty) {
        empty(
            reply,
            self.node(ino).and_then(|n| self.finish(&n, fh, false)),
        );
    }

    fn release(
        &self,
        _: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        empty(
            reply,
            self.node(ino).and_then(|n| self.finish(&n, fh, true)),
        );
    }
}
