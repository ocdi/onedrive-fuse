//! Only the mounted client may retarget journal rows and inodes. Review
//! refreshes each affected remote directory once, outside FUSE locks. The
//! selection filters the review. Decisions still take only one-use tickets.
use super::{Contents, Index, Mount};
use crate::{
    cache::Cache,
    conflict_protocol::{Choice, Conflict, Reply, Request, socket},
    drive::{Drive, Item, Listing, Version, split},
};
use anyhow::{Context, Result, ensure};
use parking_lot::{Mutex, RwLock};
use rusqlite::params;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixListener,
    },
    path::Path,
    sync::{Arc, OnceLock, mpsc},
    thread,
    time::Duration,
};

pub(super) struct Server {
    _sync: Option<crate::desktop::Server>,
    pub(super) desktop: Arc<OnceLock<UnixListener>>,
    dir: File,
    stop: Option<mpsc::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Server {
    pub(super) fn start(mount: &Mount) -> Result<Self> {
        let dir = File::open(
            mount
                .cache
                .blobs
                .parent()
                .context("Missing state directory")?,
        )?;
        let path = socket(&dir);
        if let Ok(meta) = path.symlink_metadata() {
            ensure!(
                meta.file_type().is_socket(),
                "Unexpected conflict socket path"
            );
            fs::remove_file(&path)?;
        }
        // Cache::open already checked that the directory is private (0700).
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        let (tx, rx) = mpsc::channel();
        let desktop = Arc::new(OnceLock::<UnixListener>::new());
        let menu = desktop.clone();
        let schedule = mount.uploads.as_ref().unwrap().rescheduler();
        let sync_cache = mount.cache.clone();
        let sync_now = mount.uploads.as_ref().unwrap().sync_now();
        let sync = crate::desktop::listen(
            "sync",
            &crate::desktop::state_id(&dir)?,
            move |request, _| {
                ensure!(request == b"sync-now", "Invalid sync request");
                sync_cache.flush_buffered_times()?;
                Ok(sync_now().to_string().into_bytes())
            },
        )
        .inspect_err(|_| event!("sync-now unavailable; continuing automatic uploads"))
        .ok();
        let mut review = Review {
            cache: mount.cache.clone(),
            drive: mount.drive.clone(),
            index: mount.index.clone(),
            namespace: mount.namespace.clone(),
            notifier: mount.notifier.clone(),
            tickets: HashMap::new(),
        };
        let worker = thread::Builder::new()
            .name("onedrive-conflicts".into())
            .spawn(move || {
                while matches!(
                    rx.recv_timeout(Duration::from_millis(100)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    // Both entry points share a single ticket store and worker.
                    let stream = listener.accept().ok().or_else(|| menu.get()?.accept().ok());
                    let Some((mut stream, _)) = stream else {
                        continue;
                    };
                    if !rustix::net::sockopt::socket_peercred(&stream)
                        .is_ok_and(|owner| owner.uid == rustix::process::getuid())
                    {
                        continue;
                    }
                    let mut handle = || -> Result<Reply> {
                        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                        stream.set_write_timeout(Some(Duration::from_secs(3)))?;
                        let mut bytes = Vec::new();
                        (&stream).take(1024 * 1024).read_to_end(&mut bytes)?;
                        match serde_json::from_slice(&bytes)? {
                            Request::Review => review.load(&[]),
                            Request::ReviewSelection(paths) => {
                                ensure!(
                                    !paths.is_empty() && paths.len() <= 256,
                                    "Invalid selection"
                                );
                                let roots = paths
                                    .iter()
                                    .map(|path| crate::scope::absolute(review.cache.root(), path))
                                    .collect::<Result<Vec<_>>>()?;
                                review.load(&roots)
                            }
                            Request::Apply { tickets, choice } => {
                                if choice == Choice::OverwriteLocal {
                                    let mut restored = 0;
                                    for ticket in &tickets {
                                        if let Some(job) = review.tickets.remove(ticket)
                                            && review.restore(job).is_ok()
                                        {
                                            restored += 1;
                                        }
                                    }
                                    return Ok(Reply::Restored {
                                        restored,
                                        skipped: tickets.len() - restored,
                                    });
                                }
                                let mut queued = 0;
                                for ticket in &tickets {
                                    if let Some(job) = review.tickets.remove(ticket)
                                        && let Ok(path) = review.queue(job, choice)
                                    {
                                        schedule(&path);
                                        queued += 1;
                                    }
                                }
                                Ok(Reply::Applied {
                                    queued,
                                    skipped: tickets.len() - queued,
                                })
                            }
                        }
                    };
                    let reply = handle().unwrap_or_else(|_| {
                        event!("conflict review failed");
                        Reply::Failed
                    });
                    if let Ok(bytes) = serde_json::to_vec(&reply) {
                        let _ = stream.write_all(&bytes);
                    }
                }
            })?;
        Ok(Self {
            _sync: sync,
            desktop,
            dir,
            stop: Some(tx),
            worker: Some(worker),
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.take();
        let _ = self.worker.take().unwrap().join();
        let _ = fs::remove_file(socket(&self.dir));
    }
}

struct Review {
    cache: Arc<Cache>,
    drive: Arc<dyn Drive>,
    index: Arc<Mutex<Index>>,
    namespace: Arc<RwLock<()>>,
    notifier: Arc<std::sync::OnceLock<fuser::Notifier>>,
    tickets: HashMap<String, Job>,
}

struct Job {
    parent_id: Option<String>,
    path: String,
    alternative: String,
    target: Option<Item>,
    edit: Option<(String, fs::Metadata)>,
    moving: Option<Version>,
}

fn sibling(name: &str, used: &mut HashSet<String>) -> String {
    let stem = Path::new(name).file_stem().unwrap().to_str().unwrap();
    let ext = &name[stem.len()..];
    for n in 2.. {
        let mut base = stem.to_owned();
        let suffix = format!(" ({n}){ext}");
        if suffix.len() >= 255 {
            return sibling("file", used);
        }
        while base.len() + suffix.len() > 255 {
            base.pop();
        }
        let candidate = format!("{base}{suffix}");
        if used.insert(candidate.to_lowercase()) {
            return candidate;
        }
    }
    unreachable!()
}

fn same_edit(current: &fs::Metadata, reviewed: &fs::Metadata) -> bool {
    current.dev() == reviewed.dev()
        && current.ino() == reviewed.ino()
        && current.len() == reviewed.len()
        && current.ctime() == reviewed.ctime()
        && current.ctime_nsec() == reviewed.ctime_nsec()
}

impl Review {
    fn load(&mut self, roots: &[String]) -> Result<Reply> {
        self.tickets.clear();
        let cache = &self.cache;
        let selected = |path: &str| {
            roots.is_empty() || roots.iter().any(|root| Path::new(path).starts_with(root))
        };
        let mut manual = cache
            .pending_folders()?
            .iter()
            .filter(|(path, s)| s == "conflict" && selected(path))
            .count();
        let mut entries = Vec::new();
        for file in cache.pending()? {
            if !selected(&file.path) {
                continue;
            }
            if file.state == "conflict" {
                let meta = cache.blobs.join(&file.blob).metadata()?;
                entries.push((
                    file.path,
                    meta.len(),
                    meta.modified().ok(),
                    Some((file.blob, meta)),
                    None,
                ));
            } else if file.state == "interrupted" {
                manual += 1;
            }
        }
        for job in cache
            .pending_moves()?
            .into_iter()
            .filter(|m| m.state == "conflict" && (selected(&m.path) || selected(&m.source)))
        {
            let (bytes, parent): (Vec<u8>, Option<String>) = cache.lookup.lock().query_row(
                "SELECT item,parent_id FROM pending_moves WHERE path=?",
                [&job.path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let item: Item = serde_json::from_slice(&bytes)?;
            let version = item.version.context("Missing move version")?;
            entries.push((
                job.path,
                item.size,
                Some(item.modified),
                None,
                Some((job.source, version, parent)),
            ));
        }
        let nonce: String =
            cache
                .lookup
                .lock()
                .query_row("SELECT hex(randomblob(16))", [], |r| r.get(0))?;
        let mut files = Vec::new();
        let mut directories = HashMap::new();
        let mut reserved = HashMap::<String, HashSet<String>>::new();
        for (path, size, modified, edit, origin) in entries {
            let (parent, name) = split(&path);
            let mut source = None;
            let mut moving = None;
            let mut complete = true;
            if let Some((from, version, parent_id)) = origin {
                // Never offer a destructive choice for a stale move source
                // or a parent that was replaced by another device.
                if let Some(id) = parent_id {
                    let (dir, child) = split(parent);
                    if !self
                        .list(&mut directories, dir)?
                        .and_then(|entries| entries.get(child))
                        .filter(|item| item.folder)
                        .and_then(|item| item.version.as_ref())
                        .is_some_and(|v| v.id == id)
                    {
                        manual += 1;
                        continue;
                    }
                }
                let (dir, child) = split(&from);
                if self
                    .list(&mut directories, dir)?
                    .and_then(|entries| entries.get(child))
                    .and_then(|item| item.version.as_ref())
                    != Some(&version)
                {
                    manual += 1;
                    continue;
                }
                complete = cache.lookup.lock().query_row(
                    "SELECT EXISTS(SELECT 1 FROM files WHERE path=? AND id=? AND etag=? AND size=? AND state='clean')",
                    params![path, version.id, version.etag, i64::try_from(size)?], |r| r.get(0))?;
                source = Some(cache.relative(&from)?.to_owned());
                moving = Some(version);
            }
            // Keep Both creates a new sibling. Bind that decision to the
            // reviewed folder, including when the original was an edit.
            let parent_id = if moving.is_none() && parent != cache.root() {
                let (dir, child) = split(parent);
                let Some(id) = self
                    .list(&mut directories, dir)?
                    .and_then(|items| items.get(child))
                    .filter(|i| i.folder)
                    .and_then(|i| i.version.as_ref())
                    .map(|v| v.id.clone())
                else {
                    manual += 1;
                    continue;
                };
                if Cache::creation_parent(&cache.lookup.lock(), &path)?.is_some_and(|old| old != id)
                {
                    manual += 1;
                    continue;
                }
                Some(id)
            } else {
                None
            };
            let Some(listing) = self.list(&mut directories, parent)? else {
                manual += 1;
                continue;
            };
            let target = listing
                .get(name)
                .filter(|item| !item.folder && complete)
                .filter(|item| {
                    item.version
                        .as_ref()
                        .is_some_and(|v| moving.as_ref().is_none_or(|m| v.id != m.id))
                });
            if !reserved.contains_key(parent) {
                let mut local = listing.clone();
                cache.overlay(parent, &mut local)?;
                reserved.insert(
                    parent.into(),
                    listing
                        .keys()
                        .chain(local.keys())
                        .map(|s| s.to_lowercase())
                        .collect(),
                );
            }
            let other = sibling(name, reserved.get_mut(parent).unwrap());
            let alternative = format!("{}/{other}", parent.trim_end_matches('/'));
            let ticket = format!("{nonce}:{}", files.len());
            let seconds = |time: std::time::SystemTime| {
                time.duration_since(std::time::UNIX_EPOCH)
                    .ok()?
                    .as_secs()
                    .try_into()
                    .ok()
            };
            files.push(Conflict {
                ticket: ticket.clone(),
                path: cache.relative(&path)?.into(),
                size,
                source,
                alternative: cache.relative(&alternative)?.into(),
                overwrite_size: target.map(|i| i.size),
                local_modified: modified.and_then(seconds),
                online_modified: target.and_then(|i| seconds(i.modified)),
                can_overwrite_local: edit.is_some() && target.is_some(),
            });
            self.tickets.insert(
                ticket,
                Job {
                    parent_id,
                    path,
                    alternative,
                    moving,
                    target: target.cloned(),
                    edit,
                },
            );
        }
        Ok(Reply::Review { files, manual })
    }

    fn list<'a>(
        &self,
        dirs: &'a mut HashMap<String, Option<Listing>>,
        dir: &str,
    ) -> Result<Option<&'a Listing>> {
        if !dirs.contains_key(dir) {
            // An entire branch can disappear between the move and review.
            // Don't treat a missing directory as empty or block other branches.
            let listing = match self.drive.list(self.cache.relative(dir)?) {
                Ok(listing) => Some(listing),
                Err(err)
                    if matches!(
                        err.downcast_ref::<io::Error>()
                            .and_then(io::Error::raw_os_error),
                        Some(libc::ENOENT | libc::ESTALE | libc::ENOTDIR | libc::ELOOP)
                    ) =>
                {
                    None
                }
                Err(err) => return Err(err),
            };
            dirs.insert(dir.into(), listing);
        }
        Ok(dirs[dir].as_ref())
    }

    /// A download replaces a closed file's journal overlay. It never enters
    /// the upload queue or changes either side of a pending move.
    fn restore(&self, job: Job) -> Result<()> {
        let cache = &self.cache;
        let path = &job.path;
        let (dir, name) = split(path);
        let (blob, reviewed) = job.edit.context("Not a file edit")?;
        let item = job.target.context("No online file")?;
        let (node, parent) = {
            let _names = self.namespace.read();
            let mut index = self.index.lock();
            let node = index.register(path.clone());
            ensure!(
                node.live.try_lock().is_some_and(|live| live.is_none()),
                "File open"
            );
            (node, index.register(dir.into()))
        };
        // The backend verifies the path and version after transferring the
        // bytes. Stage and sync the entire file without holding FUSE locks.
        let previous = cache.snapshot(dir)?;
        let staged = cache.stage_for(&*self.drive, path, Some(&item), false, true)?;
        {
            let _names = self.namespace.read();
            ensure!(
                self.index
                    .lock()
                    .paths
                    .get(path)
                    .is_some_and(|n| Arc::ptr_eq(n, &node)),
                "File moved"
            );
            let _writer = node.writer.try_lock().context("Busy")?;
            let live = node.live.try_lock().context("Busy")?;
            ensure!(
                live.is_none() && !cache.local_only(path)? && cache.move_view(path)?.is_none(),
                "File in use"
            );
            let mut listing = parent.listing.try_lock().context("Listing busy")?;
            // A delta invalidation or another directory refresh may have
            // arrived while the verified bytes were being flushed to disk.
            ensure!(cache.snapshot(dir)? == previous, "Listing changed");
            let current = cache.blobs.join(&blob).metadata()?;
            ensure!(same_edit(&current, &reviewed), "Local edit changed");
            cache.replace_conflict(path, &blob, &item, staged)?;
            if let Some((_, entries)) = listing.as_mut() {
                entries.insert(name.into(), item);
            }
        }
        if let Some(notify) = self.notifier.get() {
            let _ = notify.inval_entry(parent.ino, std::ffi::OsStr::new(name));
            let _ = notify.inval_inode(node.ino, 0, 0);
        }
        event!("conflict resolved with online copy");
        if cache.evict().is_err() {
            event!("cache eviction failed after local replacement");
        }
        Ok(())
    }

    fn queue(&self, job: Job, choice: Choice) -> Result<String> {
        let names = self.namespace.write();
        let cache = &self.cache;
        let path = &job.path;
        let (dir, _) = split(path);
        let (dest, target) = match choice {
            Choice::Overwrite => (
                path,
                Some(
                    job.target
                        .and_then(|i| i.version)
                        .context("No safe target")?,
                ),
            ),
            Choice::KeepBoth => (&job.alternative, None),
            Choice::OverwriteLocal => anyhow::bail!("Local replacement cannot be uploaded"),
        };
        let mut index = self.index.lock();
        // Writes through an existing handle don't need the namespace lock.
        // Hold live through the journal update and only resume a completed save.
        let node = index.paths.get(path).cloned();
        // An upload may have recorded the conflict but still be publishing
        // the failure to the open handle.
        let _writer = node
            .as_ref()
            .map(|n| n.writer.try_lock().context("Busy"))
            .transpose()?;
        let mut guard = node
            .as_ref()
            .map(|n| n.live.try_lock().context("Busy"))
            .transpose()?;
        let open = guard.as_deref_mut().and_then(Option::as_mut);
        if let Some(live) = open.as_ref() {
            ensure!(
                choice == Choice::Overwrite
                    && job.moving.is_none()
                    && !live.native
                    && !live.dirty
                    && live.working.is_none()
                    && (!live.failed || live.upload_failed),
                "File still open"
            );
            let (_, reviewed) = job.edit.as_ref().context("No reviewed edit")?;
            let Contents::Complete(file) = &live.contents else {
                anyhow::bail!("Incomplete file");
            };
            ensure!(same_edit(&file.metadata()?, reviewed), "Local edit changed");
        }
        if dest != path {
            ensure!(
                index
                    .paths
                    .get(dest)
                    .is_none_or(|node| node.live.try_lock().is_some_and(|live| live.is_none())),
                "File still open"
            );
            cache.require_clean(dest)?;
            ensure!(index.open_descendant(dest).is_none(), "Destination in use");
            ensure!(
                !index.paths.get(dir).is_some_and(|node| {
                    node.listing
                        .lock()
                        .as_ref()
                        .is_some_and(|(_, listing)| listing.contains_key(split(dest).1))
                }),
                "New occupant at the destination"
            );
            ensure!(
                !cache.lookup.lock().query_row(
                    "SELECT EXISTS(SELECT 1 FROM local_dirs WHERE path=?)",
                    [dest],
                    |r| r.get::<_, bool>(0)
                )?,
                "Local directory exists"
            );
            cache.discard(dest)?;
        }
        let mut db = cache.db.lock();
        let tx = db.transaction()?;
        let n = if let Some(version) = job.moving {
            let n = tx.execute(
                "UPDATE pending_moves SET path=?,replacement=?,state='queued'
                 WHERE path=? AND state='conflict'",
                params![
                    dest,
                    target.as_ref().map(serde_json::to_vec).transpose()?,
                    path
                ],
            )?;
            Cache::rekey(&tx, path, dest, &version, &version)?;
            n
        } else {
            if dest != path {
                tx.execute("DELETE FROM creation_parents WHERE path=?", [path])?;
                if let Some(id) = job.parent_id {
                    tx.execute(
                        "INSERT OR REPLACE INTO creation_parents VALUES(?,?)",
                        params![dest, id],
                    )?;
                }
            }
            tx.execute(
                "UPDATE files SET path=?,id=?,etag=?,state='queued'
                  WHERE path=? AND state='conflict' AND blob=?",
                params![
                    dest,
                    target.as_ref().map(|v| &v.id),
                    target.as_ref().map(|v| &v.etag),
                    path,
                    job.edit.as_ref().context("Missing edit")?.0
                ],
            )?
        };
        ensure!(n == 1, "Conflict changed during review");
        if dest != path {
            tx.execute("UPDATE directories SET checked=-2 WHERE path=?", [dir])?;
        }
        tx.commit()?;
        if let Some(live) = open {
            live.failed = false;
            live.upload_failed = false;
        }
        drop(guard);
        drop(db);
        if dest != path {
            let parent = index.register(dir.into());
            let old = index.register(path.clone());
            index.relocate(dest, None);
            index.relocate(path, Some(dest));
            *parent.listing.lock() = None;
            drop(index);
            drop(names);
            // This rename came from the tray, outside a kernel rename
            // request. Drop both dentries before returning the decision,
            // otherwise opening the original name can read the sibling.
            if let Some(notify) = self.notifier.get() {
                for key in [path, dest] {
                    let _ = notify.inval_entry(parent.ino, std::ffi::OsStr::new(split(key).1));
                }
                let _ = notify.inval_inode(old.ino, -1, 0);
                let _ = notify.inval_inode(parent.ino, -1, 0);
            }
        }
        event!("conflict decision queued choice={choice:?}");
        Ok(dest.clone())
    }
}

#[cfg(test)]
#[test]
fn overwrite_online_resumes_completed_open_save() -> Result<()> {
    use crate::drive::Local;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    let remote = root.join("document");
    fs::write(&remote, b"original")?;
    let mount = Mount::new(
        Box::new(Local(root)),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::ZERO,
    )?
    .with_write_back()?;
    let uploads = mount.uploads.as_ref().unwrap();
    let path = "/document";
    let node = mount.index.lock().register(path.into());
    let writer = mount.begin(&node, super::OpenFlags(libc::O_RDWR), false)?;
    fs::write(&remote, b"changed remotely")?;
    mount.write_at(&node, 0, b"my edits")?;
    mount.finish(&node, writer, false)?;
    uploads.wait_for_folder(path);
    let mut review = Review {
        cache: mount.cache.clone(),
        drive: mount.drive.clone(),
        index: mount.index.clone(),
        namespace: mount.namespace.clone(),
        notifier: mount.notifier.clone(),
        tickets: HashMap::new(),
    };
    let ticket = |review: &mut Review| -> Result<Job> {
        review.load(&[])?;
        Ok(review.tickets.drain().next().context("Missing conflict")?.1)
    };
    let job = ticket(&mut review)?;
    ensure!(review.queue(job, Choice::KeepBoth).is_err());
    let job = ticket(&mut review)?;
    ensure!(review.restore(job).is_err());
    // A second remote change after review must still trigger a conflict.
    let job = ticket(&mut review)?;
    fs::write(&remote, b"new remote revision")?;
    uploads.schedule(&review.queue(job, Choice::Overwrite)?);
    uploads.wait_for_folder(path);
    assert_eq!(fs::read(&remote)?, b"new remote revision");
    let job = ticket(&mut review)?;
    uploads.schedule(&review.queue(job, Choice::Overwrite)?);
    uploads.wait_for_folder(path);
    assert_eq!(fs::read(&remote)?, b"my edits");
    mount.write_at(&node, 0, b"new edit")?;
    mount.finish(&node, writer, true)?;
    uploads.wait_for_folder(path);
    assert_eq!(fs::read(remote)?, b"new edit");
    Ok(())
}

#[cfg(test)]
#[test]
fn keep_both_checks_creation_parent_before_and_after_review() -> Result<()> {
    use crate::drive::Local;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    let folder = root.join("nested");
    fs::create_dir_all(&folder)?;
    let id = Local::item(&folder)?.version.unwrap().id;
    let drive = Arc::new(Local(root.clone()));
    let cache = Arc::new(Cache::open(&tmp.path().join("state"), 0)?);
    cache.bind(&*drive)?;
    cache
        .db
        .lock()
        .execute("INSERT INTO members VALUES('/','nested',?,1)", [&id])?;
    let path = "/nested/file";
    let mut file = cache.acquire(&*drive, path, None, true, true)?;
    file.write_all(b"private")?;
    cache.enqueue(path, &file, None)?;
    cache.release(path)?;
    fs::write(folder.join("file"), b"competing")?;
    assert!(cache.upload(&*drive, path).is_err());
    let mut review = Review {
        cache: cache.clone(),
        drive: drive.clone(),
        index: Default::default(),
        namespace: Default::default(),
        notifier: Default::default(),
        tickets: Default::default(),
    };
    let original = root.join("original");
    fs::rename(&folder, &original)?;
    fs::create_dir(&folder)?;
    assert!(matches!(review.load(&[])?, Reply::Review { manual: 1, .. }));
    assert!(review.tickets.is_empty());
    fs::remove_dir(&folder)?;
    fs::rename(&original, &folder)?;
    review.load(&[])?;
    let job = review.tickets.drain().next().unwrap().1;
    fs::rename(&folder, &original)?;
    fs::create_dir(&folder)?;
    let sibling = review.queue(job, Choice::KeepBoth)?;
    assert_eq!(Cache::creation_parent(&cache.lookup.lock(), path)?, None);
    assert_eq!(
        Cache::creation_parent(&cache.lookup.lock(), &sibling)?,
        Some(id)
    );
    assert!(cache.upload(&*drive, &sibling).is_err());
    assert_eq!(cache.pending()?[0].state, "conflict");
    assert!(fs::read_dir(&folder)?.next().is_none());
    Ok(())
}
