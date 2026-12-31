use super::*;
use crate::drive::{UploadDeferred, Version};
use std::{fs, path::Path, sync::mpsc};

// A real write-back mount with a disposable backend. The probe waits on a
// channel so the test can inspect and replace saved bytes during the outage.
struct Intermittent {
    network: Arc<crate::drive::Connectivity>,
    disconnect_on_list: Arc<std::sync::atomic::AtomicBool>,
    local: Local,
    online: std::sync::atomic::AtomicBool,
    probe: mpsc::Sender<()>,
    resume: Mutex<mpsc::Receiver<()>>,
    attempts: Arc<AtomicU64>,
    delay: Duration,
}

impl Drive for Intermittent {
    fn connectivity(&self) -> Option<&Arc<crate::drive::Connectivity>> {
        Some(&self.network)
    }
    fn identity(&self) -> String {
        self.local.identity()
    }
    fn probe_connection(&self) -> Result<()> {
        self.probe.send(())?;
        self.resume.lock().recv_timeout(Duration::from_secs(10))?;
        self.online.store(true, Ordering::Release);
        Ok(())
    }
    fn list(&self, path: &str) -> Result<Listing> {
        if self.disconnect_on_list.swap(false, Ordering::Relaxed) {
            self.network.manager(Some(false));
            return Err(error(libc::ENETDOWN));
        }
        if self.attempts.load(Ordering::Relaxed) > 0 && !self.online.load(Ordering::Acquire) {
            bail!("unexpected remote listing while reconnecting")
        }
        self.local.list(path)
    }
    fn upload(&self, path: &str, version: Option<&Version>, source: &Path) -> Result<Item> {
        self.attempts.fetch_add(1, Ordering::Relaxed);
        if path == "/locked" {
            return Err(error(libc::EBUSY).context(crate::drive::UploadLocked(self.delay)));
        }
        if !self.online.load(Ordering::Acquire) {
            return Err(error(libc::ENETDOWN).context(UploadDeferred(self.delay)));
        }
        self.local.upload(path, version, source)
    }
    fn download(&self, path: &str, v: &Version, dest: &mut File) -> Result<()> {
        self.local.download(path, v, dest)
    }
    fn read_range(&self, path: &str, item: &Item, offset: u64, dest: &mut [u8]) -> Result<()> {
        self.local.read_range(path, item, offset, dest)
    }
    fn mkdir(&self, _: &str) -> Result<()> {
        unreachable!()
    }
    fn rename(&self, _: &str, _: &str, _: &Version, _: Option<Replacement<'_>>) -> Result<Item> {
        unreachable!()
    }
    fn remove_file(&self, _: &str, _: &Version) -> Result<()> {
        unreachable!()
    }
}

#[test]
fn replacement_during_create_staging_cannot_rebind_save() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir_all(drive.0.join("folder"))?;
    let cache = Cache::open(&tmp.path().join("state"), 0)?;
    cache.bind(&drive)?;
    cache.store_directory("/", &drive.list("/")?)?;
    let path = "/folder/file";
    let observed = cache.observed_parent(&cache.lookup.lock(), path)?;
    let staged = cache.stage_for(&drive, path, None, true, true)?;
    fs::rename(drive.0.join("folder"), drive.0.join("old"))?;
    fs::create_dir(drive.0.join("folder"))?;
    cache.store_directory("/", &drive.list("/")?)?;
    assert!(
        cache
            .install_checked(path, None, true, staged, observed.as_deref())
            .is_err()
    );
    assert!(cache.pending()?.is_empty());
    Ok(())
}

#[test]
fn child_save_follows_renamed_folder_without_grandparent_refresh() -> Result<()> {
    for ttl in [Duration::ZERO, Duration::from_secs(60)] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("remote");
        fs::create_dir_all(root.join("before/child"))?;
        let mount = Mount::new(
            Box::new(Local(root.clone())),
            Cache::open(&tmp.path().join("state"), 0)?,
            true,
            ttl,
        )?
        .with_write_back()?;
        let src = mount.index.lock().register("/before".into());
        let dst = mount.index.lock().register("/after".into());
        let child = mount.index.lock().register("/before/child".into());
        mount.lookup_item(&child)?.unwrap();
        mount.move_remote(&src, &dst, RenameFlags::empty())?;
        for path in ["/after/new", "/after/child/new"] {
            let file = mount.cache.acquire(&*mount.drive, path, None, true, true)?;
            mount.cache.enqueue(path, &file, None)?;
            mount.cache.release(path)?;
            crate::writeback::with_queue_retry(|| mount.cache.upload(&*mount.drive, path))?;
        }
        assert!(root.join("after/new").exists() && root.join("after/child/new").exists());
    }
    Ok(())
}

#[test]
fn legacy_unbound_creation_waits_for_manual_sync() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let root = tmp.path().join("remote");
    fs::create_dir_all(root.join("nested"))?;
    let drive = Local(root.clone());
    let cache = Cache::open(&state, 0)?;
    cache.bind(&drive)?;
    let path = "/nested/new";
    let file = cache.acquire(&drive, path, None, true, true)?;
    cache.enqueue(path, &file, None)?;
    cache.release(path)?;
    cache.db.lock().execute_batch("DROP TRIGGER clear_creation_parent; DROP TRIGGER finish_creation; DROP TABLE creation_parents;")?;
    drop(cache);
    let cache = Cache::open(&state, 0)?;
    cache.bind(&drive)?;
    assert!(crate::writeback::with_queue_retry(|| cache.upload(&drive, path)).is_err());
    assert_eq!(cache.pending()?[0].state, "pending");
    assert!(!root.join("nested/new").exists());
    cache.upload(&drive, path)?;
    assert!(root.join("nested/new").exists());
    Ok(())
}

#[test]
fn zero_ttl_parent_refresh_detaches_replaced_subtree_before_reconnect() -> Result<()> {
    for desktop in [false, true] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("remote");
        fs::create_dir_all(root.join("folder/child"))?;
        fs::write(root.join("folder/child/file"), b"old")?;
        let mount = Mount::new(
            Box::new(Local(root.clone())),
            Cache::open(&tmp.path().join("state"), 0)?,
            true,
            Duration::ZERO,
        )?
        .with_write_back()?;
        for path in ["/folder", "/folder/child", "/folder/child/file"] {
            let node = mount.index.lock().register(path.into());
            mount.lookup_item(&node)?.unwrap();
        }
        fs::rename(root.join("folder"), root.join("old"))?;
        fs::create_dir(root.join("folder"))?;
        let node = mount.index.lock().register("/folder".into());
        if desktop {
            actions::Actions::new(&mount).fetch(
                "/",
                Instant::now(),
                &Default::default(),
                actions::Fetch::Desktop,
            )?;
        } else {
            mount.lookup_item(&node)?.unwrap();
        }
        mount
            .uploads
            .as_ref()
            .unwrap()
            .reconnect("/test", Duration::from_secs(120));
        for path in ["/folder/child", "/folder/child/file"] {
            let node = mount.index.lock().register(path.into());
            assert!(mount.item(&node, true).is_err());
        }
    }
    Ok(())
}

#[test]
fn remote_deletion_disappears_on_refresh_after_a_cold_read_fails() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    fs::write(root.join("note"), b"original")?;
    let mount = Mount::new(
        Box::new(Local(root.clone())),
        Cache::open(&tmp.path().join("state"), 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let node = mount.child(INodeNo(1), OsStr::new("note"))?;
    let item = mount.lookup_item(&node)?.unwrap();
    fs::remove_file(root.join("note"))?;
    let err = mount
        .cache
        .read_range(
            &*mount.drive,
            &node.path,
            &item,
            &mut Window::default(),
            0,
            &mut [0; 8],
        )
        .unwrap_err();
    assert_eq!(errno(err), Errno::ENOENT);
    // Expire the in-memory listing without sleeping or dropping the disk snapshot.
    mount.parent(&node).listing.lock().as_mut().unwrap().0 = None;
    assert!(mount.lookup_item(&node)?.is_none());
    let snapshot = mount.cache.browse_snapshot("/")?.unwrap();
    assert!(!snapshot.items.contains_key("note"));
    assert!(mount.cache.pending()?.is_empty());
    drop(mount);
    assert!(!root.join("note").try_exists()?);
    Ok(())
}

#[test]
fn remote_deletion_preserves_queued_edit_for_rescue_after_restart() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let drive = Local(tmp.path().join("remote"));
    fs::create_dir(&drive.0)?;
    let remote = drive.0.join("note");
    fs::write(&remote, b"old")?;
    let state = tmp.path().join("state");
    {
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        let listing = drive.list("/")?;
        let file = cache.acquire(&drive, "/note", listing.get("note"), false, true)?;
        cache.start_edit("/note")?;
        file.write_all_at(b"saved", 0)?;
        cache.enqueue("/note", &file, None)?;
        cache.release("/note")?;
        fs::remove_file(&remote)?;
        assert!(cache.upload(&drive, "/note").is_err());
    }
    let cache = Cache::open(&state, 0)?;
    cache.bind(&drive)?;
    assert_eq!(cache.pending()?[0].state, "conflict");
    let recovered = tmp.path().join("recovered");
    cache.rescue("/note", &recovered)?;
    assert_eq!(fs::read(recovered)?, b"saved");
    assert!(!remote.try_exists()?);
    assert!(cache.pending()?.is_empty());
    Ok(())
}

#[test]
fn zero_ttl_ignores_folder_identity_from_previous_mount() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir_all(root.join("nested"))?;
    let state = tmp.path().join("state");
    {
        let mount = Mount::new(
            Box::new(Local(root.clone())),
            Cache::open(&state, 0)?,
            true,
            Duration::from_secs(60),
        )?;
        let folder = mount.index.lock().register("/nested".into());
        mount.lookup_item(&folder)?.unwrap();
    }
    fs::rename(root.join("nested"), root.join("old"))?;
    fs::create_dir(root.join("nested"))?;
    let mount = Mount::new(
        Box::new(Local(root.clone())),
        Cache::open(&state, 0)?,
        true,
        Duration::ZERO,
    )?;
    let folder = mount.index.lock().register("/nested".into());
    mount.lookup_item(&folder)?.unwrap();
    let path = "/nested/new";
    let file = mount.cache.acquire(&*mount.drive, path, None, true, true)?;
    mount.cache.enqueue(path, &file, None)?;
    mount.cache.release(path)?;
    mount.cache.upload(&*mount.drive, path)?;
    assert!(root.join("nested/new").exists());
    let second = "/nested/second";
    let file = mount
        .cache
        .acquire(&*mount.drive, second, None, true, true)?;
    mount.cache.enqueue(second, &file, None)?;
    mount.cache.release(second)?;
    fs::rename(root.join("nested"), root.join("moved"))?;
    fs::create_dir(root.join("nested"))?;
    assert!(
        crate::writeback::with_queue_retry(|| mount.cache.upload(&*mount.drive, second)).is_err()
    );
    assert_eq!(mount.cache.pending()?[0].state, "conflict");
    assert!(!root.join("nested/second").exists());
    Ok(())
}

#[test]
fn busy_sync_now_socket_allows_write_back_startup() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    let state = tmp.path().join("state");
    let cache = Cache::open(&state, 0)?;
    let id = crate::desktop::state_id(&fs::File::open(&state)?)?;
    let _busy = crate::desktop::listener("sync", &id)?;
    let mount = Mount::new(Box::new(Local(root)), cache, true, Duration::from_secs(60))?
        .with_write_back()?;
    assert!(mount.uploads.is_some());
    assert!(mount.conflicts.is_some());
    Ok(())
}

#[test]
fn foreground_lock_survives_sync_now() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    fs::write(root.join("locked"), b"before")?;
    let attempts = Arc::new(AtomicU64::default());
    let delay = Duration::from_secs(180);
    let drive = Intermittent {
        network: Arc::default(),
        disconnect_on_list: Arc::default(),
        local: Local(root),
        online: Default::default(),
        probe: mpsc::channel().0,
        resume: Mutex::new(mpsc::channel().1),
        attempts: attempts.clone(),
        delay,
    };
    let state = tmp.path().join("state");
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&state, 0)?,
        true,
        Duration::from_secs(60),
    )?
    .with_write_back()?;
    let node = mount.index.lock().register("/locked".into());
    let writer = mount.begin(&node, OpenFlags(libc::O_WRONLY | libc::O_TRUNC), false)?;
    // Keep the upload worker from establishing the lock before mutation_item.
    let names = mount.namespace.write();
    mount.finish(&node, writer, true)?;
    let start = Instant::now();
    assert!(
        mount
            .mutation_item(&node, false)
            .unwrap_err()
            .is::<crate::drive::UploadLocked>()
    );
    drop(names);
    assert_eq!(crate::sync_now(&state)?, 0);
    assert!(mount.uploads.as_ref().unwrap().deadline("/locked") >= start + delay);
    drop(mount);
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    Ok(())
}

#[test]
fn foreground_throttle_pauses_workers_but_allows_atomic_replacement() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("remote");
    fs::create_dir(&root)?;
    fs::write(root.join("file"), b"original")?;
    fs::write(root.join("target"), b"existing")?;
    fs::write(root.join("ranged"), b"uncached")?;
    let (probe, _started) = mpsc::channel();
    let (_resume, go) = mpsc::channel();
    let attempts = Arc::new(AtomicU64::default());
    let delay = Duration::from_secs(120);
    let drive = Intermittent {
        network: Arc::default(),
        disconnect_on_list: Arc::default(),
        local: Local(root.clone()),
        online: Default::default(),
        probe,
        resume: Mutex::new(go),
        attempts: attempts.clone(),
        delay,
    };
    let cache = Cache::open(&tmp.path().join("state"), 0)?;
    cache.pin(&drive, "/target")?;
    let mount =
        Mount::new(Box::new(drive), cache, true, Duration::from_millis(1))?.with_write_back()?;
    let uploads = mount.uploads.as_ref().unwrap();
    let node = mount.index.lock().register("/file".into());
    let target = mount.index.lock().register("/target".into());
    let temp = mount.index.lock().register("/temp".into());
    let version = mount.lookup_item(&target)?.unwrap().version;
    let item = mount.lookup_item(&node)?;
    let ranged = mount.index.lock().register("/ranged".into());
    let reader = mount.begin(&ranged, OpenFlags(libc::O_RDONLY), false)?;
    let _names = mount.namespace.write();
    for (path, original) in [("/file", item.as_ref()), ("/temp", None)] {
        let file = mount
            .cache
            .acquire(&*mount.drive, path, original, true, true)?;
        file.write_all_at(b"saved", 0)?;
        mount.cache.enqueue(path, &file, None)?;
        mount.cache.release(path)?;
        uploads.schedule(path);
    }
    assert!(
        mount
            .mutation_item(&node, false)
            .unwrap_err()
            .is::<UploadDeferred>()
    );
    assert_eq!(uploads.pause_delay(), Some(delay));
    assert_eq!(
        mount
            .try_local_move(&temp, &ranged, RenameFlags::empty())
            .unwrap_err()
            .downcast_ref::<io::Error>()
            .and_then(io::Error::raw_os_error),
        Some(libc::ENETDOWN)
    );
    assert!(mount.cache.queued("/temp")?.is_some());
    mount.finish(&ranged, reader, true)?;
    *mount.parent(&target).listing.lock() = None;
    assert!(mount.try_local_move(&temp, &target, RenameFlags::empty())?);
    assert_eq!(mount.cache.queued("/target")?.unwrap().version, version);
    assert!(mount.cache.queued("/file")?.is_some());
    drop(_names);
    drop(mount);
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    assert_eq!(fs::read(root.join("target"))?, b"existing");
    Ok(())
}

#[test]
fn link_loss_uses_cached_reads_and_holds_writes_until_the_probe_succeeds() -> Result<()> {
    for writable in [false, true] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("remote");
        fs::create_dir(&root)?;
        fs::write(root.join("file"), b"original")?;
        let (probe, started) = mpsc::channel();
        let (resume, go) = mpsc::channel();
        let attempts = Arc::new(AtomicU64::default());
        let network = Arc::new(crate::drive::Connectivity::default());
        let disconnect_on_list = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let drive = Intermittent {
            network: network.clone(),
            disconnect_on_list: disconnect_on_list.clone(),
            local: Local(root.clone()),
            online: Default::default(),
            probe,
            resume: Mutex::new(go),
            attempts: attempts.clone(),
            delay: Duration::ZERO,
        };
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.pin(&drive, "/file")?;
        let mut mount = Mount::new(Box::new(drive), cache, writable, Duration::from_nanos(1))?;
        if writable {
            mount = mount.with_write_back()?;
        }
        let node = mount.index.lock().register("/file".into());
        mount.lookup_item(&node)?;
        *mount.parent(&node).listing.lock() = None;
        if writable {
            network.manager(Some(false));
        } else {
            // An expired foreground lookup discovers the outage itself.
            disconnect_on_list.store(true, Ordering::Relaxed);
            assert!(mount.item(&node, true)?.is_some());
        }
        assert_eq!(
            mount.reconnect_reporter()(),
            Some("Network: reconnecting\n")
        );
        let reader = mount.begin(&node, OpenFlags(libc::O_RDONLY), false)?;
        assert!(matches!(
            node.live.lock().as_ref().unwrap().contents,
            Contents::Complete(_)
        ));
        assert!(matches!(
            &*mount.parent(&node).listing.lock(),
            Some((None, _))
        ));
        mount.finish(&node, reader, true)?;
        if !writable {
            mount.ttl = Duration::ZERO;
            assert!(mount.item(&node, true).is_err());
        }
        if writable {
            let writer = mount.begin(&node, OpenFlags(libc::O_WRONLY | libc::O_TRUNC), false)?;
            mount.finish(&node, writer, true)?;
            assert_eq!(mount.cache.pending()?[0].state, "queued");
        }
        network.manager(Some(true));
        started.recv_timeout(Duration::from_secs(5))?;
        assert_eq!(
            mount.reconnect_reporter()(),
            Some("Network: reconnecting\n")
        );
        assert_eq!(attempts.load(Ordering::Relaxed), 0);
        assert_eq!(fs::read(root.join("file"))?, b"original");
        resume.send(())?;
        if let Some(uploads) = &mount.uploads {
            uploads.wait_for_reconnect();
            uploads.wait_for_folder("/file");
            assert_eq!(attempts.load(Ordering::Relaxed), 1);
            assert!(mount.cache.pending()?.is_empty());
            assert!(fs::read(root.join("file"))?.is_empty());
        }
    }
    Ok(())
}

#[test]
fn reconnect_uploads_latest_save_and_preserves_competing_edit() -> Result<()> {
    for conflict in [false, true] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("remote");
        fs::create_dir(&root)?;
        fs::write(root.join("file"), b"original")?;
        fs::write(root.join("pinned"), b"available")?;
        let (probe, started) = mpsc::channel();
        let (resume, go) = mpsc::channel();
        let attempts = Arc::new(AtomicU64::default());
        let drive = Intermittent {
            network: Arc::default(),
            disconnect_on_list: Arc::default(),
            local: Local(root.clone()),
            online: Default::default(),
            probe,
            resume: Mutex::new(go),
            attempts: attempts.clone(),
            delay: Duration::ZERO,
        };
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.pin(&drive, "/pinned")?;
        let mount = Mount::new(Box::new(drive), cache, true, Duration::from_millis(1))?
            .with_write_back()?;
        let uploads = mount.uploads.as_ref().unwrap();
        let node = mount.index.lock().register("/file".into());
        let save = |bytes: &[u8]| -> Result<()> {
            let h = mount.begin(&node, OpenFlags(libc::O_WRONLY | libc::O_TRUNC), false)?;
            mount.modify(
                &node,
                node.live.lock().as_mut().unwrap(),
                false,
                Some(bytes.len() as u64),
                |f| f.write_all_at(bytes, 0),
            )?;
            mount.finish(&node, h, true)
        };
        save(b"first")?;
        uploads.wait_for_folder("/file");
        started.recv_timeout(Duration::from_secs(6))?;
        assert_eq!(
            mount.reconnect_reporter()(),
            Some("Write-back: reconnecting\n")
        );
        assert_eq!(mount.cache.pending()?[0].state, "queued");
        *mount.parent(&node).listing.lock() = None;
        let pinned = mount.index.lock().register("/pinned".into());
        let reader = mount.begin(&pinned, OpenFlags(libc::O_RDONLY), false)?;
        assert!(matches!(
            &*mount.parent(&node).listing.lock(),
            Some((None, _))
        ));
        assert!(mount.item(&pinned, true)?.is_some());
        assert!(matches!(
            &pinned.live.lock().as_ref().unwrap().contents,
            Contents::Complete(_)
        ));
        mount.finish(&pinned, reader, true)?;
        let dest = mount.index.lock().register("/renamed".into());
        assert_eq!(
            mount
                .try_local_move(&pinned, &dest, RenameFlags::empty())
                .unwrap_err()
                .downcast_ref::<io::Error>()
                .and_then(io::Error::raw_os_error),
            Some(libc::ENETDOWN)
        );
        save(b"latest bytes")?;
        assert_eq!(
            mount
                .mutation_item(&node, true)
                .unwrap_err()
                .downcast_ref::<io::Error>()
                .and_then(io::Error::raw_os_error),
            Some(libc::ENETDOWN)
        );
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        assert_eq!(fs::read(root.join("file"))?, b"original");
        if conflict {
            fs::write(root.join("file"), b"another writer")?;
        }
        resume.send(())?;
        // Shutdown drains an online queue; ensure recovery happens before it.
        uploads.wait_for_reconnect();
        uploads.wait_for_folder("/file");
        assert!(mount.reconnect_reporter()().is_none());
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        if conflict {
            assert_eq!(fs::read(root.join("file"))?, b"another writer");
            let pending = mount.cache.pending()?;
            assert_eq!(pending[0].state, "conflict");
            assert_eq!(
                fs::read(mount.cache.blobs.join(&pending[0].blob))?,
                b"latest bytes"
            );
        } else {
            assert!(mount.cache.pending()?.is_empty());
            assert_eq!(fs::read(root.join("file"))?, b"latest bytes");
        }
    }
    Ok(())
}

#[test]
fn remote_folder_rename_preserves_pending_edit_across_reconnect() -> Result<()> {
    for reuse_name in [false, true] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("remote");
        let state = tmp.path().join("state");
        let drive = Local(root.clone());
        fs::create_dir_all(root.join("before"))?;
        fs::write(root.join("before/note"), b"original")?;
        fs::write(root.join("before/sibling"), b"untouched")?;
        let path = "/before/note";
        {
            let cache = Cache::open(&state, 0)?;
            cache.bind(&drive)?;
            cache.store_directory("/", &drive.list("/")?)?;
            let listing = drive.list("/before")?;
            cache.store_directory("/before", &listing)?;
            let file = cache.acquire(&drive, path, listing.get("note"), false, true)?;
            cache.start_edit(path)?;
            file.write_all_at(b"-local", 8)?;
            cache.enqueue(path, &file, None)?;
            cache.release(path)?;
        }
        fs::rename(root.join("before"), root.join("after"))?;
        if reuse_name {
            fs::create_dir(root.join("before"))?;
            fs::write(root.join("before/note"), b"unrelated")?;
        }
        {
            let mount = Mount::new(
                Box::new(Local(root.clone())),
                Cache::open(&state, 0)?,
                true,
                Duration::ZERO,
            )?
            .with_write_back()?;
            let parent = mount.node(INodeNo(1))?;
            assert!(mount.with_listing(&parent, false, |items| items.contains_key("after"))?);
            mount.recover_saved_files(path)?;
        }
        let cache = Cache::open(&state, 0)?;
        cache.bind(&drive)?;
        assert!(cache.pending_deletes()?.is_empty());
        let pending = cache.pending()?;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].path, path);
        assert_eq!(
            pending[0].state,
            if reuse_name { "conflict" } else { "pending" }
        );
        let recovered = tmp.path().join("recovered");
        cache.rescue(path, &recovered)?;
        assert_eq!(fs::read(recovered)?, b"original-local");
        assert!(cache.pending()?.is_empty());
        assert_eq!(fs::read(root.join("after/note"))?, b"original");
        assert_eq!(fs::read(root.join("after/sibling"))?, b"untouched");
        assert_eq!(fs::read_dir(root.join("after"))?.count(), 2);
        assert_eq!(root.join("before").try_exists()?, reuse_name);
        if reuse_name {
            assert_eq!(fs::read(root.join("before/note"))?, b"unrelated");
            assert_eq!(fs::read_dir(root.join("before"))?.count(), 1);
        }
    }
    Ok(())
}
