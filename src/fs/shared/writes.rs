//! Synchronous owner edits. Neither ordinary paths nor the ordinary
//! write-back journal may be used to route an operation to another drive.
use super::{CATALOG, Drive, Entry, Mount, Shared, Shortcut, error, join, split, valid_name};
use crate::drive::{Item, Replacement, Version};
use anyhow::{Result, bail, ensure};
use fuser::{FileAttr, FileHandle, FileType, INodeNo, RenameFlags, SetAttr};
use parking_lot::{Condvar, Mutex};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs::{self, File},
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct Writers {
    // Only shared namespace changes and writer creation use this lock.
    // Never hold the registry or the ordinary namespace across Graph.
    mutation: Mutex<()>,
    open: Mutex<HashMap<FileHandle, Arc<Writer>>>,
    closed: Condvar,
}

struct Writer {
    ino: INodeNo,
    path: Mutex<String>,
    parent: Arc<Entry>,
    alias: String,
    link: Shortcut,
    edit: Mutex<Edit>,
}

struct Edit {
    dir: Option<tempfile::TempDir>,
    file: File,
    version: Version,
    dirty: bool,
    failed: bool,
}

impl Edit {
    fn change(&mut self, op: impl FnOnce(&File) -> std::io::Result<()>) -> Result<()> {
        if self.failed {
            bail!(error(libc::EIO));
        }
        self.dirty = true;
        op(&self.file).inspect_err(|_| self.failed = true)?;
        Ok(())
    }
}

impl Drop for Edit {
    fn drop(&mut self) {
        if self.dirty
            && let Some(dir) = self.dir.take()
        {
            let _ = dir.keep();
            event!("shared edit retained for recovery");
            eprintln!("Shared file save failed. Run status to locate the private recovery copy.");
        }
    }
}

fn name(value: &OsStr) -> Result<&str> {
    value
        .to_str()
        .filter(|s| valid_name(s) && !s.contains(['\\', ':']))
        .ok_or_else(|| error(libc::EINVAL))
}

fn version(item: &Item) -> Result<&Version> {
    item.version.as_ref().ok_or_else(|| error(libc::ESTALE))
}

fn folder_id<'a>(entry: &'a Entry, link: &'a Shortcut) -> Result<&'a str> {
    if entry.kind() != FileType::Directory {
        bail!(error(libc::ENOTDIR));
    }
    if entry.path == "/" {
        Ok(&link.folder)
    } else {
        Ok(&version(&entry.item)?.id)
    }
}

impl Writers {
    fn get(&self, ino: INodeNo, fh: FileHandle) -> Option<Arc<Writer>> {
        self.open.lock().get(&fh).filter(|w| w.ino == ino).cloned()
    }

    pub(super) fn size(&self, ino: INodeNo) -> Option<u64> {
        let writer = self.open.lock().values().find(|w| w.ino == ino).cloned()?;
        Some(writer.edit.try_lock()?.file.metadata().ok()?.len())
    }

    pub(super) fn available(&self, key: &str, path: &str) -> Result<()> {
        // RELEASE may arrive shortly after the editor has closed a temp file.
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut open = self.open.lock();
        while open.values().any(|w| {
            w.parent.key == key
                && Path::new(&w.path.lock().to_lowercase()).starts_with(path.to_lowercase())
        }) {
            if self.closed.wait_until(&mut open, deadline).timed_out() {
                bail!(error(libc::EBUSY));
            }
        }
        Ok(())
    }
}

impl Shared {
    fn parent_for_write(&self, mount: &Mount, ino: INodeNo) -> Result<Arc<Entry>> {
        mount.writable()?;
        if ino == CATALOG {
            bail!(error(libc::EPERM));
        }
        let parent = self.entry(ino)?;
        if parent.kind() != FileType::Directory {
            bail!(error(libc::ENOTDIR));
        }
        Ok(parent)
    }

    fn owner(
        &self,
        mount: &Mount,
        parent: &Entry,
        alias: &str,
        link: &Shortcut,
    ) -> Result<Box<dyn Drive>> {
        mount
            .drive
            .shared_parent(alias, link, &parent.path, folder_id(parent, link)?)
            .inspect_err(|_| self.invalidate_access(&parent.key))
    }

    // A nested shortcut can expose the same owner directory at another
    // relative path. Match its stable drive and folder IDs across roots.
    fn expire(&self, parent: &Entry) {
        let reg = self.registry.read();
        let links: HashMap<_, _> = reg.aliases.values().map(|a| (&a.key, &a.link)).collect();
        let target = links
            .get(&parent.key)
            .and_then(|link| Some((&link.drive, folder_id(parent, link).ok()?)));
        let mut paths = HashSet::from([(parent.key.clone(), parent.path.clone())]);
        let mut dirs = Vec::new();
        for dir in &reg.entries {
            if dir.kind() == FileType::Directory
                && ((dir.key == parent.key && dir.path == parent.path)
                    || target.is_some_and(|(drive, id)| {
                        links.get(&dir.key).is_some_and(|link| {
                            &link.drive == drive && folder_id(dir, link).ok() == Some(id)
                        })
                    }))
            {
                paths.insert((dir.key.clone(), dir.path.clone()));
                dirs.push(dir.clone());
            }
        }
        for (key, _) in &paths {
            self.invalidate_reads(key);
        }
        drop(reg);
        for dir in dirs {
            *dir.children.lock() = None;
        }
        self.revision.fetch_add(1, Ordering::Release);
        for (key, path) in paths {
            self.purge(&key, Some(&path));
        }
    }

    fn stage(
        &self,
        mount: &Mount,
        parent: &Entry,
        path: &str,
    ) -> Result<(tempfile::TempDir, File)> {
        let root = mount.cache.blobs.with_file_name("shared-edits");
        let _reservation = mount.cache.reserve_save(8192)?;
        fs::create_dir_all(&root)?;
        ensure!(
            root.symlink_metadata()?.is_dir(),
            "Invalid shared edit directory"
        );
        let dir = tempfile::Builder::new().prefix("edit-").tempdir_in(&root)?;
        let meta = File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(dir.path().join("info.json"))?;
        serde_json::to_writer(&meta, &serde_json::json!({"key":parent.key, "path":path}))?;
        meta.sync_all()?;
        let staged = tempfile::NamedTempFile::new_in(dir.path())?;
        staged.as_file().try_lock()?;
        let file = staged.persist_noclobber(dir.path().join("data"))?;
        File::open(dir.path())?.sync_all()?;
        File::open(&root)?.sync_all()?;
        Ok((dir, file))
    }

    fn track(&self, writer: Writer) -> FileHandle {
        let fh = FileHandle(self.next_handle.fetch_add(1, Ordering::Relaxed));
        self.writers.open.lock().insert(fh, Arc::new(writer));
        fh
    }

    pub(super) fn open_writer(
        &self,
        mount: &Mount,
        ino: INodeNo,
        truncate: bool,
        pid: u32,
    ) -> Result<FileHandle> {
        mount.writable()?;
        let _mutation = self.writers.mutation.lock();
        let entry = self.entry(ino)?;
        if entry.kind() != FileType::RegularFile {
            bail!(error(libc::EINVAL));
        }
        self.writers.available(&entry.key, &entry.path)?;
        if !truncate && self.recent.blocked(ino, pid) {
            bail!(error(libc::ECANCELED));
        }
        let parent = self.parent_for_write(mount, entry.parent)?;
        let (alias, link) = self.verified_alias(&*mount.drive, &parent)?;
        let owner = self.owner(mount, &parent, &alias, &link)?;
        let path = format!("/{}", split(&entry.path).1);
        let version = version(&entry.item)?.clone();
        let denied = |e: &anyhow::Error| self.invalidate_denied(&entry.key, e);
        let current = owner.checked_file(&path, &version).inspect_err(denied)?;
        if current.size != entry.item.size {
            self.invalidate_access(&entry.key);
            bail!(error(libc::ESTALE));
        }
        let (dir, mut file) = self.stage(mount, &parent, &entry.path)?;
        if !truncate {
            let _reservation = mount.cache.reserve(current.size, true, Some(&file))?;
            let relative = format!("{alias}{}", entry.path);
            let transfer = mount.cache.live.download(&relative, current.size);
            let result = owner
                .download_checked(&path, &version, &mut file, &|| transfer.check())
                .inspect_err(denied);
            let result = transfer.finish().and(result);
            self.recent.record(ino, pid, &result);
            result?;
            file.set_modified(current.modified)?;
            ensure!(
                file.metadata()?.len() == current.size,
                "Incomplete shared download"
            );
        }
        Ok(self.track(Writer {
            ino: entry.ino,
            path: Mutex::new(entry.path.clone()),
            parent,
            alias,
            link,
            edit: Mutex::new(Edit {
                dir: Some(dir),
                file,
                version,
                dirty: truncate,
                failed: false,
            }),
        }))
    }

    pub(in crate::fs) fn create(
        &self,
        mount: &Mount,
        ino: INodeNo,
        child: &OsStr,
    ) -> Result<(FileAttr, FileHandle)> {
        let _mutation = self.writers.mutation.lock();
        let parent = self.parent_for_write(mount, ino)?;
        let child = name(child)?;
        let path = join(&parent.path, child);
        self.writers.available(&parent.key, &path)?;
        let (alias, link) = self.verified_alias(&*mount.drive, &parent)?;
        let owner = self.owner(mount, &parent, &alias, &link)?;
        let (dir, file) = self.stage(mount, &parent, &path)?;
        // Reserve the name exclusively with the owner before acknowledging
        // creation. Subsequent saves are conditional on this exact item.
        let created = owner.upload(&format!("/{child}"), None, &dir.path().join("data"));
        self.expire(&parent);
        let item = created?;
        ensure!(
            !item.folder && item.size == 0,
            "Unexpected shared create result"
        );
        let version = version(&item)?.clone();
        let entry = self
            .registry
            .write()
            .register(ino, &parent.key, &path, None, item);
        let attr = self.attr(mount, entry.ino)?;
        let fh = self.track(Writer {
            ino: entry.ino,
            path: Mutex::new(path),
            parent,
            alias,
            link,
            edit: Mutex::new(Edit {
                dir: Some(dir),
                file,
                version,
                dirty: false,
                failed: false,
            }),
        });
        Ok((attr, fh))
    }

    pub(in crate::fs) fn write(
        &self,
        mount: &Mount,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<()> {
        let writer = self
            .writers
            .get(ino, fh)
            .ok_or_else(|| error(libc::EBADF))?;
        let mut edit = writer.edit.lock();
        let _reservation = mount
            .cache
            .reserve_save(crate::cache::Cache::write_span(offset, data.len()))
            .inspect_err(|_| edit.failed = true)?;
        edit.change(|f| f.write_all_at(data, offset))
    }

    pub(in crate::fs) fn read_edit(
        &self,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> Option<Result<Vec<u8>>> {
        let writer = self.writers.get(ino, fh)?;
        Some((|| {
            let mut buf = vec![0; size as usize];
            let n = writer.edit.lock().file.read_at(&mut buf, offset)?;
            buf.truncate(n);
            Ok(buf)
        })())
    }

    fn writer_owner(&self, mount: &Mount, writer: &Writer) -> Result<Box<dyn Drive>> {
        if !self
            .registry
            .read()
            .aliases
            .get(&writer.alias)
            .is_some_and(|a| a.key == writer.parent.key && a.link.id == writer.link.id)
        {
            bail!(error(libc::ESTALE));
        }
        mount
            .drive
            .verify_shortcut(&writer.alias, &writer.link)
            .inspect_err(|_| self.invalidate_access(&writer.parent.key))?;
        self.owner(mount, &writer.parent, &writer.alias, &writer.link)
    }

    // Caller holds this handle's edit lock. Keep the inode valid across
    // fsync and an editor renaming its still-open temporary file.
    fn publish_file(&self, writer: &Writer, path: String, item: Item) {
        let mut reg = self.registry.write();
        let slot = (writer.ino.0 - super::FIRST - 1) as usize;
        let old = &reg.entries[slot];
        let before = (old.parent, split(&old.path).1.to_owned());
        if reg.index.get(&before) == Some(&writer.ino) {
            reg.index.remove(&before);
        }
        reg.index
            .insert((writer.parent.ino, split(&path).1.to_owned()), writer.ino);
        *writer.path.lock() = path.clone();
        reg.entries[slot] = Arc::new(Entry {
            ino: writer.ino,
            parent: writer.parent.ino,
            key: writer.parent.key.clone(),
            path,
            link: None,
            item,
            children: Arc::default(),
        });
    }

    fn save(&self, mount: &Mount, writer: &Writer, edit: &mut Edit) -> Result<()> {
        if edit.failed {
            bail!(error(libc::EIO));
        }
        if !edit.dirty {
            return Ok(());
        }
        edit.file.sync_all()?;
        let owner = self.writer_owner(mount, writer)?;
        let location = writer.path.lock().clone();
        let path = format!("/{}", split(&location).1);
        let saved = owner.upload(
            &path,
            Some(&edit.version),
            &edit.dir.as_ref().unwrap().path().join("data"),
        )?;
        ensure!(
            !saved.folder && saved.size == edit.file.metadata()?.len(),
            "Shared upload size mismatch"
        );
        let current = owner.checked_file(&path, version(&saved)?)?;
        ensure!(
            current.size == saved.size,
            "Shared upload verification failed"
        );
        edit.version = version(&current)?.clone();
        edit.dirty = false;
        self.publish_file(writer, location, current);
        Ok(())
    }

    pub(in crate::fs) fn finish(
        &self,
        mount: &Mount,
        ino: INodeNo,
        fh: FileHandle,
        release: bool,
    ) -> Result<()> {
        let Some(writer) = self.writers.get(ino, fh) else {
            return Ok(());
        };
        let mut edit = writer.edit.lock();
        let dirty = edit.dirty;
        let result = self.save(mount, &writer, &mut edit);
        if result.is_err() {
            edit.failed = true;
        }
        drop(edit);
        if dirty {
            self.expire(&writer.parent);
        }
        if release {
            self.writers.open.lock().remove(&fh);
            self.writers.closed.notify_all();
        }
        result
    }

    pub(in crate::fs) fn setattr(
        &self,
        mount: &Mount,
        ino: INodeNo,
        changes: SetAttr,
        fh: Option<FileHandle>,
        pid: u32,
    ) -> Result<FileAttr> {
        mount.writable()?;
        let current = self.attr(mount, ino)?;
        if changes.mode.is_some_and(|m| m.bits() != current.perm)
            || changes.uid.is_some_and(|id| id != current.uid)
            || changes.gid.is_some_and(|id| id != current.gid)
        {
            bail!(error(libc::EOPNOTSUPP));
        }
        if let Some(size) = changes.size {
            let handle = match fh {
                Some(fh) => fh,
                None => self.open_writer(mount, ino, size == 0, pid)?,
            };
            let writer = self
                .writers
                .get(ino, handle)
                .ok_or_else(|| error(libc::EBADF))?;
            let result = {
                let mut edit = writer.edit.lock();
                mount
                    .cache
                    .reserve_save(4096)
                    .inspect_err(|_| edit.failed = true)
                    .and_then(|_reservation| edit.change(|f| f.set_len(size)))
            };
            if fh.is_none() {
                let saved = self.finish(mount, ino, handle, true);
                result?;
                saved?;
            } else {
                result?;
            }
        }
        if let Some(fuser::TimeOrNow::SpecificTime(time)) = changes.mtime {
            if current.kind != FileType::RegularFile {
                bail!(error(libc::EOPNOTSUPP));
            }
            let _mutation = self.writers.mutation.lock();
            if let Some(writer) = fh.and_then(|handle| self.writers.get(ino, handle)) {
                let mut edit = writer.edit.lock();
                if edit.dirty {
                    edit.change(|file| file.set_modified(time))?;
                } else {
                    let owner = self.writer_owner(mount, &writer)?;
                    let location = writer.path.lock().clone();
                    let path = format!("/{}", split(&location).1);
                    let result = owner.set_modified(&path, &edit.version, time);
                    self.expire(&writer.parent);
                    let saved = result?;
                    edit.version = version(&saved)?.clone();
                    edit.file.set_modified(saved.modified)?;
                    self.publish_file(&writer, location, saved);
                }
            } else {
                let entry = self.entry(ino)?;
                self.writers.available(&entry.key, &entry.path)?;
                let parent = self.parent_for_write(mount, entry.parent)?;
                let (alias, link) = self.verified_alias(&*mount.drive, &parent)?;
                let owner = self.owner(mount, &parent, &alias, &link)?;
                let path = format!("/{}", split(&entry.path).1);
                let result = owner.set_modified(&path, version(&entry.item)?, time);
                self.expire(&parent);
                let saved = result?;
                let mut reg = self.registry.write();
                let slot = (ino.0 - super::FIRST - 1) as usize;
                reg.entries[slot] = Arc::new(Entry {
                    ino,
                    parent: entry.parent,
                    key: entry.key.clone(),
                    path: entry.path.clone(),
                    link: None,
                    item: saved,
                    children: Arc::default(),
                });
            }
        }
        self.attr(mount, ino)
    }

    pub(in crate::fs) fn mkdir(
        &self,
        mount: &Mount,
        ino: INodeNo,
        child: &OsStr,
    ) -> Result<FileAttr> {
        let _mutation = self.writers.mutation.lock();
        let parent = self.parent_for_write(mount, ino)?;
        let child = name(child)?;
        let (alias, link) = self.verified_alias(&*mount.drive, &parent)?;
        let owner = self.owner(mount, &parent, &alias, &link)?;
        let result = owner.create_folder(&format!("/{child}"));
        self.expire(&parent);
        let item = result?;
        ensure!(
            item.folder && item.version.is_some(),
            "Unexpected shared folder result"
        );
        let entry = self.registry.write().register(
            ino,
            &parent.key,
            &join(&parent.path, child),
            None,
            item,
        );
        self.attr(mount, entry.ino)
    }

    pub(in crate::fs) fn remove(
        &self,
        mount: &Mount,
        ino: INodeNo,
        child: &OsStr,
        folder: bool,
    ) -> Result<()> {
        let _mutation = self.writers.mutation.lock();
        let parent = self.parent_for_write(mount, ino)?;
        let child = name(child)?;
        let (_, children) = self.children(mount, ino, Some(child), false)?;
        let entry = children.get(child).ok_or_else(|| error(libc::ENOENT))?;
        self.writers.available(&parent.key, &entry.path)?;
        if entry.item.folder != folder {
            bail!(error(if folder { libc::ENOTDIR } else { libc::EISDIR }));
        }
        let (alias, link) = self.verified_alias(&*mount.drive, &parent)?;
        let owner = self.owner(mount, &parent, &alias, &link)?;
        let path = format!("/{child}");
        let result = if folder {
            owner.remove_dir(&path, version(&entry.item)?)
        } else {
            owner.remove_file(&path, version(&entry.item)?)
        };
        self.expire(&parent);
        result
    }

    pub(in crate::fs) fn rename(
        &self,
        mount: &Mount,
        from: (INodeNo, &OsStr),
        to: (INodeNo, &OsStr),
        flags: RenameFlags,
    ) -> Result<()> {
        let _mutation = self.writers.mutation.lock();
        let src = self.parent_for_write(mount, from.0)?;
        let dst = self.parent_for_write(mount, to.0)?;
        if src.key != dst.key {
            bail!(error(libc::EXDEV));
        }
        if !(flags - RenameFlags::RENAME_NOREPLACE).is_empty() {
            bail!(error(libc::EOPNOTSUPP));
        }
        let (old, new) = (name(from.1)?, name(to.1)?);
        let source = join(&src.path, old);
        let target = join(&dst.path, new);
        let writer = self
            .writers
            .open
            .lock()
            .values()
            .find(|w| w.parent.key == src.key && *w.path.lock() == source && src.path == dst.path)
            .cloned();
        if writer.is_none() {
            self.writers.available(&src.key, &source)?;
        }
        self.writers.available(&dst.key, &target)?;
        let (_, children) = self.children(mount, from.0, Some(old), false)?;
        let file = children.get(old).ok_or_else(|| error(libc::ENOENT))?;
        let expected = version(&file.item)?;
        let (_, others) = self.children(mount, to.0, Some(new), false)?;
        let existing = others.get(new);
        if existing.is_some() && flags.contains(RenameFlags::RENAME_NOREPLACE) {
            bail!(error(libc::EEXIST));
        }
        if source == target {
            return Ok(());
        }
        if Path::new(&target).starts_with(&source) {
            bail!(error(libc::EINVAL));
        }
        let a = format!("/{old}");
        let b = format!("/{new}");
        if let Some(writer) = writer {
            // GIO commits a replacement before closing the temporary file.
            // Preserve the observed destination version across that upload.
            let mut edit = writer.edit.lock();
            if &edit.version != expected
                || folder_id(&writer.parent, &writer.link)? != folder_id(&dst, &writer.link)?
            {
                bail!(error(libc::ESTALE));
            }
            if existing.is_some_and(|e| e.item.folder) {
                bail!(error(libc::EISDIR));
            }
            let result = (|| {
                self.save(mount, &writer, &mut edit)?;
                let owner = self.writer_owner(mount, &writer)?;
                let data = edit.dir.as_ref().unwrap().path().join("data");
                let replace = match existing {
                    Some(other) => Some(Replacement {
                        target: version(&other.item)?,
                        contents: &data,
                    }),
                    None => None,
                };
                let moved = owner.rename(&a, &b, &edit.version, replace)?;
                edit.version = version(&moved)?.clone();
                self.publish_file(&writer, target, moved);
                Ok(())
            })();
            if result.is_err() {
                // The temp upload may have succeeded before replacement
                // failed. Editors can unlink the temp file during cleanup.
                edit.failed = true;
                edit.dirty = true;
            }
            self.expire(&src);
            return result;
        }
        let (alias, link) = self.verified_alias(&*mount.drive, &src)?;
        let owner = self.owner(mount, &src, &alias, &link)?;
        let result = if src.path != dst.path {
            if existing.is_some() {
                bail!(error(libc::EEXIST));
            }
            self.owner(mount, &dst, &alias, &link)?;
            let root = mount
                .drive
                .shared_parent(&alias, &link, "/", &link.folder)
                .inspect_err(|e| self.invalidate_denied(&src.key, e))?;
            root.move_file(&source, &target, expected, Some(folder_id(&dst, &link)?))
        } else if let Some(other) = existing {
            if file.item.folder || other.item.folder {
                bail!(error(libc::EEXIST));
            }
            // Editors save by renaming a temporary file over the original.
            // Use the same conditional destination update as the main drive.
            let mut tmp = tempfile::NamedTempFile::new_in(&mount.cache.blobs)?;
            let _reservation = mount
                .cache
                .reserve(file.item.size, true, Some(tmp.as_file()))?;
            let denied = |e: &anyhow::Error| self.invalidate_denied(&src.key, e);
            owner.checked_file(&a, expected).inspect_err(denied)?;
            owner
                .download(&a, expected, tmp.as_file_mut())
                .inspect_err(denied)?;
            tmp.as_file().set_modified(file.item.modified)?;
            ensure!(
                tmp.as_file().metadata()?.len() == file.item.size,
                "Incomplete replacement"
            );
            mount
                .drive
                .verify_shortcut(&alias, &link)
                .inspect_err(denied)?;
            self.owner(mount, &src, &alias, &link)?.rename(
                &a,
                &b,
                expected,
                Some(Replacement {
                    target: version(&other.item)?,
                    contents: tmp.path(),
                }),
            )
        } else {
            owner.rename(&a, &b, expected, None)
        };
        self.expire(&src);
        self.expire(&dst);
        result.map(drop)
    }
}
