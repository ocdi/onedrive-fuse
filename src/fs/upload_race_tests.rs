use super::*;
use crate::drive::Version;
use std::{fs, path::Path, sync::mpsc, thread};

const TIMEOUT: Duration = Duration::from_secs(10);

#[path = "../../tests/support/docx.rs"]
mod fixture;
use fixture::docx;

#[test]
fn onlyoffice_rejects_understated_directory_count() -> Result<()> {
    let mut data = docx("test")?;
    let image = data
        .windows(13)
        .position(|w| w == b"image payload")
        .unwrap();
    data[image] ^= 1;
    let footer = data.len() - 22;
    data[footer + 8..footer + 12].copy_from_slice(&[4, 0, 4, 0]);
    let file = tempfile::tempfile()?;
    file.write_all_at(&data, 0)?;
    assert!(onlyoffice::complete(&file, data.len() as u64).is_err());
    Ok(())
}

#[test]
fn onlyoffice_rejects_overflowing_zip64_member_in_classic_archive() -> Result<()> {
    let mut data = docx("test")?;
    // Add a ZIP64 compressed size to the first central directory record.
    let dir = data.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    let name = u16::from_le_bytes(data[dir + 28..dir + 30].try_into()?);
    let extra = dir + 46 + usize::from(name);
    assert_eq!(&data[dir + 30..dir + 32], &[0, 0]);
    data[dir + 20..dir + 24].copy_from_slice(&u32::MAX.to_le_bytes());
    data[dir + 30..dir + 32].copy_from_slice(&12u16.to_le_bytes());
    data.splice(
        extra..extra,
        [1, 0, 8, 0].into_iter().chain(u64::MAX.to_le_bytes()),
    );
    let end = data.len() - 22;
    data[end + 12..end + 16].copy_from_slice(&u32::try_from(end - dir)?.to_le_bytes());
    let file = tempfile::tempfile()?;
    file.write_all_at(&data, 0)?;
    assert!(onlyoffice::complete(&file, data.len() as u64).is_err());
    Ok(())
}

#[test]
fn onlyoffice_requires_a_complete_rewrite_and_preserves_conflicts() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    let state = tmp.path().join("state");
    fs::create_dir(&root)?;
    let remote = root.join("test.docx");
    let path = "/test.docx";
    let old = docx("original document")?;
    fs::write(&remote, &old)?;
    let mount = Mount::new(
        Box::new(Local(root.clone())),
        Cache::open(&state, 0)?,
        true,
        Duration::ZERO,
    )?
    .with_write_back()?;
    let node = mount.index.lock().register(path.into());
    let writer = mount.begin(&node, OpenFlags(libc::O_RDWR), false)?;
    let uploads = mount.uploads.as_ref().unwrap();
    let save = |data: &[u8]| -> Result<()> {
        mount.write_at(&node, 0, data)?;
        mount.resize(&node, Some(writer), data.len() as u64, None)
    };
    let edit = docx("edited")?;
    save(&edit)?; // No lock.
    assert_eq!(mount.cache.pending()?[0].state, "editing");
    uploads.office_changed("/.~lock.test.docx#", OfficeLock::Created);
    // Rewriting just a prefix leaves a valid old archive on disk.
    mount.write_at(&node, 0, &edit[..10])?;
    mount.resize(&node, Some(writer), edit.len() as u64, None)?;
    assert_eq!(uploads.sync_now()(), 0);
    let other = fixture::docx_from("other editor", "OtherEditor/1")?;
    save(&other)?;
    assert_eq!(uploads.sync_now()(), 0);
    assert_eq!(mount.cache.pending()?[0].state, "editing");
    mount.finish(&node, writer, false)?;
    uploads.wait_for_folder(path);
    assert_eq!(fs::read(&remote)?, other);
    // A readable prefix and a damaged entry are insufficient.
    save(&edit[..edit.len() - 1])?;
    assert_eq!(uploads.sync_now()(), 0);
    let mut corrupt = edit.clone();
    let i = corrupt.windows(6).position(|w| w == b"edited").unwrap();
    corrupt[i] ^= 1;
    save(&corrupt)?;
    assert_eq!(uploads.sync_now()(), 0);
    assert_eq!(fs::read(&remote)?, other);
    save(&edit)?;
    // An unfinished replacement must leave the acknowledged revision intact,
    // even when Sync Now forces its timer to run.
    mount.write_at(&node, 0, b"partial")?;
    assert_eq!(uploads.sync_now()(), 1);
    uploads.wait_for_folder(path);
    assert_eq!(fs::read(&remote)?, other);
    let queued = mount.cache.queued(path)?.unwrap();
    assert_eq!(fs::read(mount.cache.blobs.join(queued.blob))?, edit);
    save(&edit)?;
    uploads.wait_for_folder(path);
    assert_eq!(fs::read(&remote)?, edit);
    let newer = docx("retained after conflict")?;
    fs::write(&remote, b"other device")?;
    save(&newer)?;
    uploads.wait_for_folder(path);
    assert!(mount.finish(&node, writer, true).is_err());
    drop(mount);
    let cache = Cache::open(&state, 0)?;
    let pending = cache.pending()?;
    assert_eq!(pending[0].state, "conflict");
    assert_eq!(fs::read(cache.blobs.join(&pending[0].blob))?, newer);
    assert_eq!(fs::read(remote)?, b"other device");
    Ok(())
}

#[test]
fn onlyoffice_edit_during_first_upload_uses_published_version() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    let (paused, reached) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    let drive = FaultDrive {
        local: Local(root.clone()),
        fault: Fault::PauseUpload {
            after_commit: false,
            paused,
            resume: Mutex::new(go),
        },
    };
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::ZERO,
    )?
    .with_write_back()?;
    let path = "/new.docx";
    let node = mount.index.lock().register(path.into());
    let writer = mount.begin(&node, OpenFlags(libc::O_RDWR), true)?;
    let uploads = mount.uploads.as_ref().unwrap();
    uploads.office_changed("/.~lock.new.docx#", OfficeLock::Created);
    let first = docx("first")?;
    let second = docx("second")?;
    mount.write_at(&node, 0, &first[..25])?;
    mount.write_at(&node, 25, &first[25..])?;
    assert_eq!(uploads.sync_now()(), 0);
    mount.resize(&node, Some(writer), first.len() as u64, None)?;
    assert_eq!(uploads.sync_now()(), 1);
    reached.recv_timeout(TIMEOUT)?;
    thread::scope(|scope| -> Result<()> {
        let edit = scope.spawn(|| mount.write_at(&node, 0, &second));
        let deadline = Instant::now() + TIMEOUT;
        while !node.writer.is_locked() {
            ensure!(Instant::now() < deadline, "writer did not start");
            thread::yield_now();
        }
        resume.send(())?;
        edit.join().unwrap()
    })?;
    assert_eq!(fs::read(root.join("new.docx"))?, first);
    mount.resize(&node, Some(writer), second.len() as u64, None)?;
    assert_eq!(uploads.sync_now()(), 1);
    reached.recv_timeout(TIMEOUT)?;
    resume.send(())?;
    uploads.wait_for_folder(path);
    assert_eq!(fs::read(root.join("new.docx"))?, second);
    mount.finish(&node, writer, true)?;
    assert!(mount.cache.pending()?.is_empty());
    Ok(())
}

struct FaultDrive {
    local: Local,
    fault: Fault,
}

enum Fault {
    DelayedListing {
        uploading: mpsc::Sender<()>,
        commit: Mutex<Option<mpsc::Receiver<()>>>,
        captured: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    },
    PauseUpload {
        after_commit: bool,
        paused: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    },
    RejectRename,
    LoseRenameReply,
}

impl Drive for FaultDrive {
    fn identity(&self) -> String {
        self.local.identity()
    }
    fn list(&self, path: &str) -> Result<Listing> {
        self.local.list(path)
    }
    fn prefetch_listing(
        &self,
        path: &str,
        folder: Option<&str>,
        allow: &dyn Fn() -> bool,
    ) -> Result<(Listing, crate::drive::Shortcuts)> {
        let page = self.local.prefetch_listing(path, folder, allow)?;
        if let Fault::DelayedListing {
            captured, resume, ..
        } = &self.fault
        {
            captured.send(())?;
            resume.lock().recv_timeout(TIMEOUT)?;
        }
        Ok(page)
    }
    fn upload(&self, path: &str, version: Option<&Version>, source: &Path) -> Result<Item> {
        if let Fault::DelayedListing {
            uploading, commit, ..
        } = &self.fault
        {
            if let Some(go) = commit.lock().take() {
                uploading.send(())?;
                go.recv_timeout(TIMEOUT)?;
            }
            return self.local.upload(path, version, source);
        }
        let Fault::PauseUpload {
            after_commit,
            paused,
            resume,
        } = &self.fault
        else {
            panic!("unexpected upload during rename");
        };
        let pause = || -> Result<()> {
            paused.send(())?;
            resume.lock().recv_timeout(TIMEOUT)?;
            Ok(())
        };
        if !after_commit {
            pause()?;
        }
        let item = self.local.upload(path, version, source)?;
        if *after_commit {
            pause()?;
        }
        Ok(item)
    }
    fn download(&self, path: &str, version: &Version, dest: &mut File) -> Result<()> {
        self.local.download(path, version, dest)
    }
    fn read_range(&self, path: &str, item: &Item, offset: u64, dest: &mut [u8]) -> Result<()> {
        self.local.read_range(path, item, offset, dest)
    }
    fn mkdir(&self, path: &str) -> Result<()> {
        self.local.mkdir(path)
    }
    fn rename(
        &self,
        from: &str,
        to: &str,
        version: &Version,
        replace: Option<Replacement<'_>>,
    ) -> Result<Item> {
        if matches!(self.fault, Fault::RejectRename) {
            return Err(error(libc::EINVAL));
        }
        let moved = self.local.rename(from, to, version, replace)?;
        if matches!(self.fault, Fault::LoseRenameReply) {
            return Err(error(libc::ETIMEDOUT));
        }
        Ok(moved)
    }
    fn remove_file(&self, path: &str, version: &Version) -> Result<()> {
        self.local.remove_file(path, version)
    }
}

fn race_first_upload(destination: Option<&str>, after_commit: bool) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    let state = tmp.path().join("state");
    fs::create_dir(&root)?;
    let (paused, reached) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    let drive = FaultDrive {
        local: Local(root.clone()),
        fault: Fault::PauseUpload {
            after_commit,
            paused,
            resume: Mutex::new(go),
        },
    };
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&state, 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let parent = INodeNo(1);
    let name = OsStr::new("note");
    let node = mount.child(parent, name)?;
    let writer = mount.begin(&node, OpenFlags(libc::O_RDWR), true)?;
    {
        let mut guard = node.live.lock();
        mount.modify(&node, guard.as_mut().unwrap(), false, Some(5), |file| {
            file.write_all_at(b"saved", 0)
        })?;
    }
    mount.finish(&node, writer, true)?;
    mount.uploads.as_ref().unwrap().rescheduler()("/note");
    reached.recv_timeout(TIMEOUT)?;
    assert_eq!(root.join("note").try_exists()?, after_commit);

    // The worker holds the inode through publication. Wait for change_name
    // to take the namespace exclusively before allowing the worker to finish.
    let namespace = mount.namespace.clone();
    let release = thread::spawn(move || -> Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        while !namespace.is_locked_exclusive() {
            ensure!(
                Instant::now() < deadline,
                "mutation never entered namespace"
            );
            thread::park_timeout(Duration::from_millis(1));
        }
        resume.send(())?;
        Ok(())
    });
    let source = destination.map(|_| (parent, name, RenameFlags::empty()));
    let result = mount.change_name(source, parent, destination.map(OsStr::new).unwrap_or(name));
    release.join().unwrap()?;
    result?;
    let old = mount.child(parent, name)?;
    assert!(mount.lookup_item(&old)?.is_none());
    if let Some(to) = destination {
        let renamed = mount.child(parent, OsStr::new(to))?;
        assert_eq!(renamed.ino, node.ino);
        assert_eq!(mount.lookup_item(&renamed)?.unwrap().size, 5);
    }
    drop(mount);

    // Shutdown drains queued deletes. Reopen the journal to catch stale work
    // that could recreate the original name on a later sync.
    let cache = Cache::open(&state, 0)?;
    cache.bind(&Local(root.clone()))?;
    assert!(cache.pending()?.is_empty());
    assert!(cache.pending_deletes()?.is_empty());
    assert!(!root.join("note").try_exists()?);
    assert_eq!(
        fs::read_dir(&root)?.count(),
        usize::from(destination.is_some())
    );
    if let Some(to) = destination {
        assert_eq!(fs::read(root.join(to))?, b"saved");
    }
    Ok(())
}

#[test]
fn rename_during_first_upload_preserves_bytes_only_at_destination() -> Result<()> {
    race_first_upload(Some("renamed"), false)?;
    race_first_upload(Some("renamed"), true)
}

#[test]
fn unlink_during_first_upload_leaves_no_remote_file() -> Result<()> {
    race_first_upload(None, false)?;
    race_first_upload(None, true)
}

#[test]
fn rename_error_refreshes_both_parents_before_retry() -> Result<()> {
    for fault in [Fault::RejectRename, Fault::LoseRenameReply] {
        let committed = matches!(fault, Fault::LoseRenameReply);
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("remote");
        fs::create_dir_all(root.join("folder"))?;
        fs::write(root.join("note"), b"saved")?;
        let drive = FaultDrive {
            local: Local(root.clone()),
            fault,
        };
        let mount = Mount::new(
            Box::new(drive),
            Cache::open(&tmp.path().join("state"), 0)?,
            true,
            Duration::from_secs(60),
        )?;
        let parent = INodeNo(1);
        let name = OsStr::new("note");
        let folder = mount.child(parent, OsStr::new("folder"))?;
        let src = mount.child(parent, name)?;
        let dst = mount.child(folder.ino, name)?;
        assert!(mount.lookup_item(&src)?.is_some());
        assert!(mount.lookup_item(&dst)?.is_none());
        let rename =
            || mount.change_name(Some((parent, name, RenameFlags::empty())), folder.ino, name);
        let expected = if committed {
            Errno::ETIMEDOUT
        } else {
            Errno::EINVAL
        };
        assert_eq!(errno(rename().unwrap_err()), expected);
        assert_eq!(mount.lookup_item(&src)?.is_some(), !committed);
        assert_eq!(mount.lookup_item(&dst)?.is_some(), committed);
        if committed {
            let target = root.join("folder/note");
            assert_eq!(fs::read(&target)?, b"saved");
            fs::write(&target, b"another editor")?;
            assert_eq!(errno(rename().unwrap_err()), Errno::ENOENT);
            assert_eq!(fs::read(target)?, b"another editor");
            assert!(!root.join("note").exists());
        } else {
            assert_eq!(fs::read(root.join("note"))?, b"saved");
            assert!(!root.join("folder/note").exists());
        }
    }
    Ok(())
}

#[test]
fn empty_file_renamed_before_dispatch_uploads_only_the_new_name() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    let mount = Mount::new(
        Box::new(Local(root.clone())),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let file = mount
        .cache
        .acquire(&*mount.drive, "/new", None, true, true)?;
    mount.cache.enqueue("/new", &file, None)?;
    mount.cache.release("/new")?;
    let parent = INodeNo(1);
    mount.change_name(
        Some((parent, OsStr::new("new"), RenameFlags::empty())),
        parent,
        OsStr::new("note"),
    )?;
    assert!(mount.cache.queued("/new")?.is_none());
    drop(mount);
    assert_eq!(fs::read(root.join("note"))?, b"");
    assert!(!root.join("new").exists());
    Ok(())
}

#[test]
fn queued_child_blocks_parent_rename_until_cancelled() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    let state = tmp.path().join("state");
    fs::create_dir_all(root.join("before"))?;
    let mount = Mount::new(
        Box::new(Local(root.clone())),
        Cache::open(&state, 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let parent = INodeNo(1);
    let name = OsStr::new("before");
    let folder = mount.child(parent, name)?;
    assert!(mount.lookup_item(&folder)?.unwrap().folder);
    // Journal the child without scheduling a worker, so dispatch cannot win.
    let path = "/before/note";
    let file = mount.cache.acquire(&*mount.drive, path, None, true, true)?;
    file.write_all_at(b"saved", 0)?;
    mount.cache.enqueue(path, &file, None)?;
    mount.cache.release(path)?;
    let rename = || {
        mount.change_name(
            Some((parent, name, RenameFlags::empty())),
            parent,
            OsStr::new("after"),
        )
    };
    assert_eq!(errno(rename().unwrap_err()), Errno::EBUSY);
    let queued = mount.cache.queued(path)?.unwrap();
    assert_eq!(fs::read(mount.cache.blobs.join(queued.blob))?, b"saved");
    assert!(!root.join("after").exists());
    mount.change_name(None, folder.ino, OsStr::new("note"))?;
    rename()?;
    drop(mount);
    let cache = Cache::open(&state, 0)?;
    cache.bind(&Local(root.clone()))?;
    assert!(cache.pending()?.is_empty());
    assert!(cache.pending_deletes()?.is_empty());
    assert!(!root.join("before").exists());
    assert_eq!(fs::read_dir(root.join("after"))?.count(), 0);
    Ok(())
}

// Exercise the same open, write, fsync and rename paths as a kernel mount.
// The Graph crash fixture kills the process while these handles are still open.
impl Mount {
    fn exercise_editor_save(&self, bytes: &[u8], replace: bool) -> Result<()> {
        let parent = INodeNo(1);
        let name = OsStr::new("file");
        let target = self.child(parent, name)?;
        let _reader = self.begin(&target, OpenFlags(libc::O_RDONLY), false)?;
        let temp = OsStr::new(".save.tmp");
        let node = if replace {
            self.child(parent, temp)?
        } else {
            target
        };
        let writer = self.begin(&node, OpenFlags(libc::O_WRONLY | libc::O_TRUNC), replace)?;
        self.write_at(&node, 0, bytes)?;
        // Synchronous fsync blocks in the upload. Offline write-back first
        // acknowledges both the local save and the editor's replacement.
        self.finish(&node, writer, false)?;
        if replace {
            self.change_name(Some((parent, temp, RenameFlags::empty())), parent, name)?;
            assert!(self.cache.queued("/file")?.is_some());
        }
        Ok(())
    }

    pub(crate) fn exercise_editor_upload(&self, bytes: &[u8], online: &dyn Drive) -> Result<()> {
        let replace = self.uploads.is_some();
        self.exercise_editor_save(bytes, replace)?;
        if replace {
            crate::writeback::with_queue_retry(|| self.cache.upload(online, "/file"))?;
        }
        bail!("upload returned before simulated crash")
    }
}

impl Mount {
    pub(crate) fn queue_disconnected_save(&self, bytes: &[u8], replace: bool) -> Result<()> {
        self.drive.connectivity().unwrap().manager(Some(false));
        self.exercise_editor_save(bytes, replace)?;
        // Make the existing timer due while disconnected. This cannot
        // schedule a missing job or wait for an offline worker.
        self.uploads.as_ref().unwrap().wait_for_folder("/file");
        Ok(())
    }

    pub(crate) fn wait_for_editor_save(&self) {
        let uploads = self.uploads.as_ref().unwrap();
        uploads.wait_for_reconnect();
        uploads.wait_for_folder("/file");
        assert!(!self.reconnecting());
    }

    pub(crate) fn recover_saved_files(&self, path: &str) -> Result<()> {
        let uploads = self.uploads.as_ref().unwrap();
        self.schedule_saved_files(uploads)?;
        uploads.wait_for_folder(path);
        Ok(())
    }
}

#[test]
fn delayed_listing_cannot_roll_back_append_offset() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let remote = tmp.path().join("remote");
    fs::create_dir(&remote)?;
    fs::write(remote.join("note"), b"old")?;
    let (uploading, started) = mpsc::channel();
    let (commit, proceed) = mpsc::channel();
    let (captured, ready) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    let mount = Mount::new(
        Box::new(FaultDrive {
            local: Local(remote.clone()),
            fault: Fault::DelayedListing {
                uploading,
                commit: Mutex::new(Some(proceed)),
                captured,
                resume: Mutex::new(go),
            },
        }),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let root = mount.node(INodeNo(1))?;
    let node = mount.child(root.ino, OsStr::new("note"))?;
    assert_eq!(mount.attr(&node)?.size, 3);
    let uploads = mount.uploads.as_ref().unwrap();
    let append = |bytes: &[u8]| -> Result<()> {
        let writer = mount.begin(&node, OpenFlags(libc::O_WRONLY | libc::O_APPEND), false)?;
        // FUSE receives an offset from the kernel for append writes.
        let end = mount.attr(&node)?.size;
        mount.write_at(&node, end, bytes)?;
        mount.finish(&node, writer, true)?;
        uploads.rescheduler()(&node.path);
        Ok(())
    };
    append(b"-first")?;
    started.recv_timeout(TIMEOUT)?;
    let actions = actions::Actions::new(&mount);
    let generation = root.invalidations.load(Ordering::Relaxed);
    thread::scope(|scope| -> Result<()> {
        let refresh = scope.spawn(|| {
            actions.fetch(
                "/",
                Instant::now(),
                &Default::default(),
                actions::Fetch::Background(&root, generation),
            )
        });
        ready.recv_timeout(TIMEOUT)?;
        commit.send(())?;
        uploads.wait_for_folder(&node.path);
        assert!(mount.cache.pending()?.is_empty());
        assert_eq!(fs::read(remote.join("note"))?, b"old-first");
        resume.send(())?;
        assert!(refresh.join().unwrap().is_err());
        Ok(())
    })?;
    let current = Local::item(&remote.join("note"))?;
    for item in [
        mount.lookup_item(&node)?.unwrap(),
        mount.cache.browse_snapshot("/")?.unwrap().items["note"].clone(),
    ] {
        assert_eq!(item.version, current.version);
        assert_eq!(item.size, 9);
    }
    append(b"-second")?;
    uploads.wait_for_folder(&node.path);
    assert!(mount.cache.pending()?.is_empty());
    assert_eq!(fs::read(remote.join("note"))?, b"old-first-second");
    Ok(())
}

#[test]
fn open_handles_follow_rename_across_listing_expiry() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let remote = tmp.path().join("remote");
    fs::create_dir_all(remote.join("folder"))?;
    fs::write(remote.join("folder/note"), b"original")?;
    let mount = Mount::new(
        Box::new(Local(remote.clone())),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?;
    let root = mount.node(INodeNo(1))?;
    let folder = mount.child(root.ino, OsStr::new("folder"))?;
    assert!(mount.lookup_item(&folder)?.unwrap().folder);
    let node = mount.child(folder.ino, OsStr::new("note"))?;
    let reader = mount.begin(&node, OpenFlags(libc::O_RDONLY), false)?;
    let writer = mount.begin(&node, OpenFlags(libc::O_RDWR), false)?;
    let rename_folder = || {
        mount.change_name(
            Some((root.ino, OsStr::new("folder"), RenameFlags::empty())),
            root.ino,
            OsStr::new("moved"),
        )
    };
    for (dir, path) in [(&root, "marker"), (&folder, "folder/marker")] {
        fs::write(remote.join(path), b"new")?;
        dir.listing.lock().as_mut().unwrap().0 = Some(Instant::now() - mount.ttl);
        assert!(mount.with_listing(dir, false, |items| items.contains_key("marker"))?);
    }
    assert_eq!(errno(rename_folder().unwrap_err()), Errno::EBUSY);
    mount.change_name(
        Some((folder.ino, OsStr::new("note"), RenameFlags::empty())),
        folder.ino,
        OsStr::new("new"),
    )?;
    let moved = mount.node(node.ino)?;
    assert_eq!(moved.path, "/folder/new");
    assert_eq!(mount.child(folder.ino, OsStr::new("new"))?.ino, node.ino);
    mount.write_at(&moved, 8, b"-edit")?;
    assert_eq!(mount.attr(&moved)?.size, 13);
    let mut buf = [0; 13];
    assert_eq!(reads::read_prefix(&mount, node.ino, &mut buf)?, buf.len());
    assert_eq!(&buf, b"original-edit");
    mount.finish(&moved, writer, true)?;
    mount.finish(&moved, reader, true)?;
    // Make the stale listing deterministic even on coarse timestamp filesystems.
    {
        let mut listing = root.listing.lock();
        let folder = listing.as_mut().unwrap().1.get_mut("folder").unwrap();
        folder.version.as_mut().unwrap().etag = "before-edit".into();
    }
    rename_folder()?;
    assert_eq!(mount.node(folder.ino)?.path, "/moved");
    assert_eq!(mount.node(node.ino)?.path, "/moved/new");
    assert_eq!(fs::read(remote.join("moved/new"))?, b"original-edit");
    assert!(!remote.join("moved/note").exists());
    assert!(!remote.join("folder").exists());
    Ok(())
}

#[test]
fn folder_rename_rejects_replacement_at_cached_path() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let remote = tmp.path().join("remote");
    fs::create_dir_all(remote.join("folder"))?;
    fs::write(remote.join("folder/note"), b"original")?;
    let mount = Mount::new(
        Box::new(Local(remote.clone())),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?;
    let root = INodeNo(1);
    let name = OsStr::new("folder");
    let folder = mount.child(root, name)?;
    assert!(mount.lookup_item(&folder)?.unwrap().folder);
    fs::rename(remote.join("folder"), remote.join("elsewhere"))?;
    fs::create_dir(remote.join("folder"))?;
    fs::write(remote.join("folder/note"), b"replacement")?;
    let result = mount.change_name(
        Some((root, name, RenameFlags::empty())),
        root,
        OsStr::new("moved"),
    );
    assert_eq!(errno(result.unwrap_err()), Errno::ESTALE);
    assert_eq!(mount.node(folder.ino)?.path, "/folder");
    assert!(!remote.join("moved").exists());
    assert_eq!(fs::read(remote.join("elsewhere/note"))?, b"original");
    assert_eq!(fs::read(remote.join("folder/note"))?, b"replacement");
    Ok(())
}
