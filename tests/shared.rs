//! Two independent drives; only the shared APIs can touch the owner.
use anyhow::{Result, bail};
use onedrive_fuse::{
    activity,
    cache::Cache,
    drive::{
        Change, DeltaPage, Drive, Item, Listing, Local, Replacement, SharedDelta, Shortcut,
        Shortcuts, Version, error, split,
    },
    fs::Mount,
    setup_protocol::VideoDownloads,
};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::unix::fs::{FileExt, symlink},
    path::Path,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Default)]
struct Access {
    disconnected: AtomicBool,
    disconnect_on_range: AtomicBool,
    replace_before_write: AtomicBool,
    video_gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    video_space_failure: AtomicBool,
    reset_video: AtomicBool,
    ignore_range: AtomicBool,
    revoked: AtomicBool,
    view_only: AtomicBool,
    locked: AtomicBool,
    bytes: AtomicUsize,
    full: AtomicUsize,
    verified_files: AtomicUsize,
    aliases: Mutex<BTreeMap<String, Shortcut>>,
    listings: Mutex<BTreeMap<String, usize>>,
    changes: Mutex<Vec<Change>>,
    hold_listings: parking_lot::Mutex<bool>,
    held_root: AtomicBool,
    root_continuations: AtomicUsize,
    child_gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    owner_lists: AtomicUsize,
    scoped: AtomicBool,
    polls: AtomicUsize,
    baselines: AtomicUsize,
    generation: AtomicUsize,
    bad_root: AtomicBool,
    delta_gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    owner_gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    block: parking_lot::Mutex<bool>,
    resume: parking_lot::Condvar,
}

impl Access {
    fn video_checkpoint(&self, check: &dyn Fn() -> Result<()>) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while *self.block.lock() {
            // Simulate a transport failure racing an acknowledged cancellation.
            if check().is_err() {
                return Err(std::io::Error::from_raw_os_error(libc::ETIMEDOUT).into());
            }
            anyhow::ensure!(Instant::now() < deadline, "Download was not cancelled");
            thread::sleep(Duration::from_millis(10));
        }
        check()
    }

    fn add(&self, path: &str, id: &str, target: &str) {
        self.aliases.lock().unwrap().insert(
            path.into(),
            Shortcut {
                id: id.into(),
                drive: "other".into(),
                folder: target.into(),
                destination: "Team documents".into(),
                owner: Some("Alex".into()),
            },
        );
    }
}

struct Drives {
    mine: Local,
    owner: Local,
    access: Arc<Access>,
}

impl Drive for Drives {
    fn disconnected(&self) -> bool {
        self.access.disconnected.load(Ordering::Relaxed)
    }
    fn identity(&self) -> String {
        self.mine.identity()
    }
    fn list(&self, path: &str) -> Result<Listing> {
        self.mine.list(path)
    }
    fn delta_root(&self) -> Result<Option<String>> {
        Ok(Some("root".into()))
    }
    fn delta_page(&self, _: Option<&str>) -> Result<DeltaPage> {
        Ok(DeltaPage {
            changes: std::mem::take(&mut *self.access.changes.lock().unwrap()),
            link: "cursor".into(),
            more: false,
        })
    }
    fn list_with_shortcuts(&self, path: &str) -> Result<(Listing, Shortcuts)> {
        *self
            .access
            .listings
            .lock()
            .unwrap()
            .entry(path.into())
            .or_default() += 1;
        let mut links = Shortcuts::new();
        for (p, link) in self.access.aliases.lock().unwrap().iter() {
            let (dir, name) = split(p);
            if path == dir {
                links.insert(name.into(), link.clone());
            }
        }
        let items = self.list(path)?;
        let mut blocked = self.access.hold_listings.lock();
        if *blocked && path == "/" {
            self.access.held_root.store(true, Ordering::Release);
        }
        if self
            .access
            .resume
            .wait_while_for(&mut blocked, |b| *b, Duration::from_secs(10))
            .timed_out()
        {
            bail!("Timed out waiting for listing release");
        }
        Ok((items, links))
    }
    fn prefetch_listing(
        &self,
        path: &str,
        folder_id: Option<&str>,
        allow: &dyn Fn() -> bool,
    ) -> Result<(Listing, Shortcuts)> {
        anyhow::ensure!(allow(), "Prefetch deferred");
        if let Some(id) = folder_id {
            self.mine.verify_folder_id(path, id)?;
        }
        let listing = self.list_with_shortcuts(path)?;
        if path == "/Work"
            && let Some((started, resume)) = self.access.child_gate.lock().unwrap().take()
        {
            started.send(())?;
            resume.recv_timeout(Duration::from_secs(5))?;
        }
        // The gate in list_with_shortcuts blocks the first page. Ask the
        // scheduler again before accepting the simulated continuation.
        if path == "/" && self.access.held_root.load(Ordering::Acquire) {
            anyhow::ensure!(allow(), "Continuation deferred");
            self.access
                .root_continuations
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(listing)
    }
    fn verify_shortcut(&self, path: &str, link: &Shortcut) -> Result<()> {
        if self.access.revoked.load(Ordering::Acquire) {
            bail!(error(libc::EACCES));
        }
        if !self
            .access
            .aliases
            .lock()
            .unwrap()
            .get(path)
            .is_some_and(|current| {
                current.id == link.id
                    && current.drive == link.drive
                    && current.folder == link.folder
            })
        {
            bail!(error(libc::ESTALE));
        }
        Ok(())
    }
    fn shared_delta(&self, link: &Shortcut, cursor: Option<&str>) -> Result<Option<SharedDelta>> {
        if !self.access.scoped.load(Ordering::Acquire) {
            return Ok(None);
        }
        let prefix = format!("owner/{}/", link.folder);
        if let Some(c) = cursor {
            assert!(c.starts_with(&prefix));
        } else {
            self.access.baselines.fetch_add(1, Ordering::Relaxed);
        }
        self.access.polls.fetch_add(1, Ordering::Relaxed);
        let gate = self.access.delta_gate.lock().unwrap().take();
        if let Some((started, wait)) = gate {
            started.send(())?;
            wait.recv_timeout(Duration::from_secs(5))?;
        }
        if self.access.revoked.load(Ordering::Acquire) {
            bail!(error(libc::EACCES));
        }
        let token = format!("{prefix}{}", self.access.generation.load(Ordering::Acquire));
        Ok(Some(SharedDelta {
            changed: cursor != Some(token.as_str()),
            cursor: token,
        }))
    }
    fn shared_children(&self, link: &Shortcut, path: &str, _folder_id: &str) -> Result<Listing> {
        assert_eq!(link.drive, "other");
        self.access.owner_lists.fetch_add(1, Ordering::Relaxed);
        if link.folder == "b" && self.access.bad_root.load(Ordering::Acquire) {
            bail!(error(libc::EINVAL));
        }
        let mut listing = self.owner.list(&format!("/{}{path}", link.folder))?;
        // Shortcut targets in this fixture use owner-relative paths as IDs.
        if link.folder == "a"
            && path == "/"
            && self.access.aliases.lock().unwrap().contains_key("/Nested")
        {
            listing
                .get_mut("nested")
                .unwrap()
                .version
                .as_mut()
                .unwrap()
                .id = "a/nested".into();
        }
        let gate = self.access.owner_gate.lock().unwrap().take();
        if let Some((started, wait)) = gate {
            started.send(())?;
            wait.recv_timeout(Duration::from_secs(5))?;
        }
        Ok(listing)
    }
    fn shared_parent(
        &self,
        alias: &str,
        link: &Shortcut,
        path: &str,
        folder_id: &str,
    ) -> Result<Box<dyn Drive>> {
        assert_eq!(link.drive, "other");
        self.verify_shortcut(alias, link)?;
        if self.access.locked.load(Ordering::Acquire) {
            bail!(error(libc::EBUSY));
        }
        if self.access.view_only.load(Ordering::Acquire)
            || self.access.revoked.load(Ordering::Acquire)
        {
            bail!(error(libc::EACCES));
        }
        let root = Local(self.owner.0.join(&link.folder));
        if self
            .access
            .replace_before_write
            .swap(false, Ordering::Relaxed)
        {
            fs::write(root.0.join("nested/new"), "replacement from owner")?;
            fs::rename(root.0.join("nested/new"), root.0.join("nested/notes"))?;
        }
        if path == "/" {
            assert_eq!(folder_id, link.folder);
            if root.0.join("clip.MTS").exists() && *self.access.block.lock() {
                return Ok(Box::new(Drives {
                    mine: root,
                    owner: Local(self.owner.0.clone()),
                    access: self.access.clone(),
                }));
            }
            return Ok(Box::new(root));
        }
        let local_id = root.existing_folder(path)?.version.unwrap().id;
        if local_id != folder_id && format!("{}{path}", link.folder) != folder_id {
            bail!(error(libc::ESTALE));
        }
        Ok(Box::new(Local(root.0.join(&path[1..]))))
    }
    fn verify_shared_file(
        &self,
        link: &Shortcut,
        path: &str,
        expected: &Item,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        check()?;
        self.access.verified_files.fetch_add(1, Ordering::Relaxed);
        let (dir, name) = path.rsplit_once('/').unwrap();
        let listing = self.owner.list(&format!("/{}{dir}", link.folder))?;
        if listing
            .get(name)
            .is_none_or(|item| item.version != expected.version || item.size != expected.size)
        {
            bail!(error(libc::ESTALE));
        }
        Ok(())
    }
    fn shared_range(
        &self,
        link: &Shortcut,
        path: &str,
        item: &Item,
        offset: u64,
        dest: &mut [u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let mut blocked = self.access.block.lock();
        if self
            .access
            .resume
            .wait_while_for(&mut blocked, |b| *b, Duration::from_secs(12))
            .timed_out()
        {
            bail!("Timed out waiting for the test to unblock shared reads");
        }
        drop(blocked);
        check()?;
        self.access.bytes.fetch_add(dest.len(), Ordering::Relaxed);
        self.owner
            .read_range(&format!("/{}{path}", link.folder), item, offset, dest)
    }
    fn prepared_shared_range(
        &self,
        read: onedrive_fuse::drive::SharedRead,
        path: &str,
        item: &Item,
        offset: u64,
        dest: &mut [u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<Vec<u8>>> {
        if self.access.ignore_range.load(Ordering::Relaxed) {
            let mut full = vec![0; item.size as usize];
            self.shared_range(read.shortcut(), path, item, 0, &mut full, check)?;
            dest.copy_from_slice(&full[offset as usize..][..dest.len()]);
            return Ok(Some(full));
        }
        self.shared_range(read.shortcut(), path, item, offset, dest, check)?;
        Ok(None)
    }
    fn download_shared(
        &self,
        _: onedrive_fuse::drive::SharedRead,
        path: &str,
        item: &Item,
        dest: &mut File,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        check()?;
        assert_eq!(path, "/clip.MTS");
        self.access.video_checkpoint(check)?;
        self.access.full.fetch_add(1, Ordering::Relaxed);
        if self.access.reset_video.load(Ordering::Relaxed) {
            dest.write_all_at(&[42; 4096], 0)?;
            bail!(error(libc::ECONNRESET));
        }
        if self
            .access
            .video_space_failure
            .swap(false, Ordering::Relaxed)
        {
            bail!(error(libc::ENOSPC));
        }
        self.owner
            .download("/a/clip.MTS", item.version.as_ref().unwrap(), dest)?;
        if let Some((started, resume)) = self.access.video_gate.lock().unwrap().take() {
            started.send(())?;
            resume.recv_timeout(Duration::from_secs(5))?;
        }
        check()
    }
    fn download_checked(
        &self,
        path: &str,
        version: &Version,
        file: &mut File,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        self.access.video_checkpoint(check)?;
        self.download(path, version, file)
    }
    fn download(&self, path: &str, version: &Version, file: &mut File) -> Result<()> {
        assert!(matches!(path, "/clip.mp4" | "/mine-temp"));
        self.access.full.fetch_add(1, Ordering::Relaxed);
        if self
            .access
            .video_space_failure
            .swap(false, Ordering::Relaxed)
        {
            bail!(error(libc::ENOSPC));
        }
        self.mine.download(path, version, file)
    }
    fn read_range(&self, path: &str, item: &Item, offset: u64, dest: &mut [u8]) -> Result<()> {
        self.mine.read_range(path, item, offset, dest)
    }
    fn read_range_checked(
        &self,
        path: &str,
        item: &Item,
        offset: u64,
        dest: &mut [u8],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let mut blocked = self.access.block.lock();
        if self
            .access
            .resume
            .wait_while_for(&mut blocked, |b| *b, Duration::from_secs(12))
            .timed_out()
        {
            bail!("Timed out waiting for ordinary reads");
        }
        drop(blocked);
        check()?;
        if path.starts_with("/preview") || path == "/clip.mp4" {
            if self
                .access
                .disconnect_on_range
                .swap(false, Ordering::Relaxed)
            {
                self.access.disconnected.store(true, Ordering::Relaxed);
                bail!(error(libc::ENETDOWN));
            }
            self.access.bytes.fetch_add(dest.len(), Ordering::Relaxed);
        }
        self.read_range(path, item, offset, dest)
    }
    fn upload(&self, path: &str, version: Option<&Version>, file: &Path) -> Result<Item> {
        assert!(
            path.starts_with("/mine-"),
            "owner upload sent to primary drive"
        );
        self.mine.upload(path, version, file)
    }
    fn mkdir(&self, _: &str) -> Result<()> {
        panic!("unexpected mkdir")
    }
    fn rename(
        &self,
        from: &str,
        to: &str,
        version: &Version,
        replacement: Option<Replacement<'_>>,
    ) -> Result<Item> {
        assert_eq!((from, to), ("/mine-temp", "/clip.mp4"));
        self.mine.rename(from, to, version, replacement)
    }
    fn remove_file(&self, path: &str, version: &Version) -> Result<()> {
        assert!(
            path.starts_with("/mine-"),
            "owner deletion sent to primary drive"
        );
        self.mine.remove_file(path, version)
    }
}

fn mount(home: &Path, access: &Arc<Access>, ttl: Duration) -> Result<Mount> {
    mount_videos(home, access, ttl, VideoDownloads::default())
}

fn mount_videos(
    home: &Path,
    access: &Arc<Access>,
    ttl: Duration,
    mode: VideoDownloads,
) -> Result<Mount> {
    let drive = Drives {
        mine: Local(home.join("mine")),
        owner: Local(home.join("owner")),
        access: access.clone(),
    };
    Mount::new(
        Box::new(drive),
        Cache::open(&home.join("state"), 1 << 20)?.with_video_downloads(mode),
        false,
        ttl,
    )?
    .with_shared_folders(true)
}

fn fixture() -> Result<(tempfile::TempDir, Arc<Access>)> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    for dir in ["mnt", "mine/Work", "owner/a/nested", "owner/b"] {
        fs::create_dir_all(home.join(dir))?;
    }
    fs::write(home.join("owner/a/nested/notes"), "owner's bytes")?;
    fs::write(home.join("owner/b/notes"), "replacement")?;
    let access = Arc::new(Access::default());
    access.add("/Projects", "ref1", "a");
    access.add("/Work/Reports", "ref2", "a");
    Ok((tmp, access))
}

fn writable(
    home: &Path,
    access: &Arc<Access>,
    write_back: bool,
) -> Result<fuser::BackgroundSession> {
    let drive = Drives {
        mine: Local(home.join("mine")),
        owner: Local(home.join("owner")),
        access: access.clone(),
    };
    let mount = Mount::new(
        Box::new(drive),
        Cache::open(&home.join("state"), 1 << 20)?,
        true,
        Duration::from_secs(15),
    )?
    .with_shared_folders(true)?;
    let mount = if write_back {
        mount.with_write_back()?
    } else {
        mount
    };
    let mut config = fuser::Config::default();
    config.n_threads = Some(8);
    config
        .mount_options
        .push(fuser::MountOption::DefaultPermissions);
    Ok(fuser::Session::new(mount, home.join("mnt"), &config)?.spawn()?)
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn writable_shortcuts_save_only_in_the_owner_and_protect_virtual_roots() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    access.add("/Second", "ref3", "b");
    let m = home.join("mnt");
    let p = m.join("Projects");
    let session = writable(home, &access, false)?;
    let key = fs::read_link(&p)?;
    assert_eq!(fs::read_dir(m.join(".shared-dest"))?.count(), 0);
    assert!(fs::create_dir(m.join(".shared-dest/random")).is_err());
    assert!(fs::remove_dir(m.join(&key)).is_err());
    // DefaultPermissions can reject a change to the 0500 catalog before
    // FUSE receives the request. Neither path may signal a copy fallback.
    assert!(matches!(
        fs::rename(m.join(&key), m.join("mine-redirect"))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EPERM | libc::EACCES)
    ));
    fs::write(m.join(&key).join("direct"), "via key")?;
    assert_eq!(fs::read(p.join("direct"))?, b"via key");
    fs::remove_file(p.join("direct"))?;
    assert!(fs::remove_dir_all(m.join(".shared-dest")).is_err());
    assert!(fs::remove_file(&p).is_err());
    assert!(fs::rename(&p, m.join("new-name")).is_err());
    fs::read_link(m.join("Work/Reports"))?;
    assert!(fs::rename(m.join("Work"), m.join("mine-work")).is_err());
    assert!(fs::create_dir(m.join("PROJECTS")).is_err());
    assert!(fs::write(m.join("mine-save"), "ordinary").is_ok());
    assert!(fs::rename(m.join("mine-save"), &p).is_err());
    assert!(fs::rename(m.join("mine-save"), p.join("other")).is_err());
    assert!(fs::rename(p.join("nested/notes"), m.join("Second/other")).is_err());
    assert_eq!(fs::read(home.join("mine/mine-save"))?, b"ordinary");
    let file = p.join("nested/notes");
    let f = File::options().read(true).write(true).open(&file)?;
    f.write_all_at(b"HELLO", 0)?;
    let mut contents = [0; 5];
    f.read_exact_at(&mut contents, 0)?;
    assert_eq!(&contents, b"HELLO");
    f.sync_all()?;
    assert_eq!(
        fs::read(home.join("owner/a/nested/notes"))?,
        b"HELLO's bytes"
    );
    f.set_len(5)?;
    f.sync_all()?;
    drop(f);
    assert_eq!(fs::read(m.join(&key).join("nested/notes"))?, b"HELLO");
    fs::write(&file, "truncated")?;
    assert_eq!(fs::read(m.join("Work/Reports/nested/notes"))?, b"truncated");
    let saved = Command::new("gio")
        .env("GIO_USE_VFS", "local")
        .arg("save")
        .arg(&file)
        .stdin(File::open(home.join("mine/mine-save"))?)
        .output()?;
    assert!(
        saved.status.success(),
        "{}",
        String::from_utf8_lossy(&saved.stderr)
    );
    assert_eq!(fs::read(&file)?, b"ordinary");
    let staged = p.join("nested/open-temp");
    let handle = File::create(&staged)?;
    handle.write_all_at(b"before", 0)?;
    assert!(Cache::shared_edits(&home.join("state"))?.is_empty());
    fs::rename(&staged, &file)?;
    handle.write_all_at(b" and after", 6)?;
    handle.sync_all()?;
    drop(handle);
    assert_eq!(fs::read(&file)?, b"before and after");
    assert!(!staged.exists());
    fs::create_dir(p.join("folder"))?;
    fs::write(p.join("folder/temp"), "replacement")?;
    fs::rename(p.join("folder/temp"), p.join("nested/temp"))?;
    fs::rename(p.join("nested/temp"), &file)?;
    assert_eq!(fs::read(home.join("owner/a/nested/notes"))?, b"replacement");
    fs::rename(&file, p.join("nested/new"))?;
    fs::remove_file(p.join("nested/new"))?;
    fs::remove_dir(p.join("folder"))?;
    assert!(!home.join("owner/a/nested/new").exists());
    assert!(!home.join("owner/a/folder").exists());
    assert!(!home.join("mine/.shared-dest").exists());
    session.umount_and_join()?;
    assert!(Cache::shared_edits(&home.join("state"))?.is_empty());
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3 and gio"]
fn gio_moves_to_a_shared_folder_and_keeps_the_source_on_denial() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let source = home.join("mnt/mine-transfer");
    let target = home.join("mnt/Projects/transfer");
    let original = home.join("mine/mine-transfer");
    let received = home.join("owner/a/transfer");
    fs::write(&original, b"transfer me")?;
    let stamp = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_001);
    File::open(&original)?.set_modified(stamp)?;
    let session = writable(home, &access, true)?;
    let transfer = || {
        Command::new("gio")
            .env("GIO_USE_VFS", "local")
            .arg("move")
            .arg(&source)
            .arg(&target)
            .output()
    };
    access.view_only.store(true, Ordering::Release);
    assert!(!transfer()?.status.success());
    assert_eq!(fs::read(&original)?, b"transfer me");
    assert!(!received.exists());
    access.view_only.store(false, Ordering::Release);
    let out = transfer()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(&received)?, b"transfer me");
    assert_eq!(received.metadata()?.modified()?, stamp);
    // The shared destination is committed before the ordinary write-back
    // source disappears locally. Shutdown drains the queued source delete.
    assert!(!source.try_exists()?);
    session.umount_and_join()?;
    assert!(!original.try_exists()?);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shared_write_back_checks_permissions_versions_and_recovery() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    let p = m.join("Projects");
    let session = writable(home, &access, true)?;
    assert!(fs::read_link(&p).is_ok());
    assert!(fs::create_dir(m.join("projects")).is_err());
    assert!(fs::create_dir(m.join(".SHARED-DEST")).is_err());
    access.view_only.store(true, Ordering::Release);
    assert_eq!(fs::read(p.join("nested/notes"))?, b"owner's bytes");
    assert!(fs::write(p.join("denied"), "cannot").is_err());
    assert!(fs::remove_file(p.join("nested/notes")).is_err());
    access.view_only.store(false, Ordering::Release);
    fs::write(p.join("new"), "online")?;
    assert_eq!(fs::read(home.join("owner/a/new"))?, b"online");
    for (flag, bytes, code) in [
        (&access.revoked, "revoked", libc::EACCES),
        (&access.locked, "locked", libc::EBUSY),
    ] {
        let f = File::create(p.join("new"))?;
        f.write_all_at(bytes.as_bytes(), 0)?;
        flag.store(true, Ordering::Release);
        assert_eq!(f.sync_all().unwrap_err().raw_os_error(), Some(code));
        flag.store(false, Ordering::Release);
        drop(f);
        assert_eq!(fs::read(home.join("owner/a/new"))?, b"online");
    }
    let file = File::create(p.join("nested/notes"))?;
    file.write_all_at(b"unsynced", 0)?;
    fs::write(home.join("owner/a/nested/notes"), "newer remote")?;
    assert!(file.sync_all().is_err());
    drop(file);
    assert_eq!(
        fs::read(home.join("owner/a/nested/notes"))?,
        b"newer remote"
    );
    let file = File::create(p.join("new"))?;
    file.write_all_at(b"retargeted", 0)?;
    access.add("/Projects", "ref1", "b");
    assert!(file.sync_all().is_err());
    drop(file);
    assert_eq!(fs::read(home.join("owner/a/new"))?, b"online");
    assert!(!home.join("owner/b/new").exists());
    session.umount_and_join()?;
    let state = home.join("state");
    let cache = Cache::open(&state, 0)?;
    cache.clear_clean()?;
    assert!(cache.pending()?.is_empty());
    let mut copies = Cache::shared_edits(&state)?
        .into_iter()
        .map(fs::read)
        .collect::<std::io::Result<Vec<_>>>()?;
    copies.sort();
    assert_eq!(
        copies,
        ["locked", "retargeted", "revoked", "unsynced"].map(|s| s.as_bytes().to_vec())
    );
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn moved_parent_cannot_redirect_a_shared_save_even_with_the_same_file_id() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let owner = home.join("owner/a");
    fs::create_dir(owner.join("replacement"))?;
    fs::hard_link(owner.join("nested/notes"), owner.join("replacement/notes"))?;
    let session = writable(home, &access, true)?;
    let edit = File::create(home.join("mnt/Projects/nested/notes"))?;
    edit.write_all_at(b"private", 0)?;
    fs::rename(owner.join("nested"), owner.join("moved"))?;
    fs::rename(owner.join("replacement"), owner.join("nested"))?;
    assert_eq!(
        edit.sync_all().unwrap_err().raw_os_error(),
        Some(libc::ESTALE)
    );
    drop(edit);
    session.umount_and_join()?;
    assert_eq!(fs::read(owner.join("nested/notes"))?, b"owner's bytes");
    assert_eq!(fs::read(owner.join("moved/notes"))?, b"owner's bytes");
    let copies = Cache::shared_edits(&home.join("state"))?;
    assert_eq!(copies.len(), 1);
    assert_eq!(fs::read(&copies[0])?, b"private");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn delta_reuses_ordinary_listings_but_rechecks_shortcut_parents() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    let state = home.join("state");
    fs::create_dir(home.join("mine/ordinary"))?;
    let mount =
        mount(home, &access, Duration::from_nanos(1))?.with_delta(Duration::from_secs(1))?;
    let _stats = activity::Server::start(&state, &mount)?;
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !activity::read(&state)?
        .lines()
        .any(|s| s.starts_with("Delta: last success 2"))
    {
        assert!(Instant::now() < deadline, "no successful baseline");
    }
    let count = |path: &str| -> Result<usize> {
        Ok(fs::read_dir(m.join(path))?
            .collect::<std::io::Result<Vec<_>>>()?
            .len())
    };
    for _ in 0..2 {
        assert_eq!(count("ordinary")?, 0);
        assert_eq!(count("Work")?, 1);
        assert_eq!(count("")?, 4); // two directories, shortcut and catalog
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let listings = access.listings.lock().unwrap();
        assert_eq!(listings["/ordinary"], 1);
        if listings["/Work"] >= 2 && listings["/"] >= 2 {
            break;
        }
        drop(listings);
        assert!(Instant::now() < deadline, "no background shortcut check");
        thread::sleep(Duration::from_millis(10));
    }
    // A new shortcut invalidates its previously ordinary parent by ID.
    let id = Local(home.join("mine")).list("/")?["ordinary"]
        .version
        .clone()
        .unwrap()
        .id;
    access.add("/ordinary/Incoming", "ref3", "b");
    access.changes.lock().unwrap().push(Change {
        id: "ref3".into(),
        deleted: false,
        file: None,
        parent: Some(id),
        name: Some("Incoming".into()),
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while count("ordinary")? == 0 {
        assert!(Instant::now() < deadline, "new shortcut was not discovered");
        thread::sleep(Duration::from_millis(50));
    }
    access.aliases.lock().unwrap().remove("/ordinary/Incoming");
    let deadline = Instant::now() + Duration::from_secs(5);
    while count("ordinary")? != 0 {
        assert!(Instant::now() < deadline, "removed shortcut still listed");
        thread::sleep(Duration::from_millis(20));
    }
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn warmup_rechecks_saved_root_before_expanding_former_folders() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    let old = home.join("mine/Former");
    fs::create_dir(&old)?;
    let first = mount(home, &access, Duration::from_secs(60))?;
    let session = fuser::Session::new(first, &m, &fuser::Config::default())?.spawn()?;
    assert!(m.join("Former").is_dir());
    session.umount_and_join()?;
    fs::remove_dir(old)?;
    access.add("/Former", "replacement", "b");
    access.listings.lock().unwrap().clear();
    *access.hold_listings.lock() = true;
    let second =
        mount(home, &access, Duration::from_secs(60))?.with_delta(Duration::from_secs(30))?;
    let state = home.join("state");
    let _stats = activity::Server::start(&state, &second)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !activity::read(&state)?.contains("Delta: last success 2") {
        assert!(Instant::now() < deadline, "no successful baseline");
        thread::sleep(Duration::from_millis(10));
    }
    let session = fuser::Session::new(second, &m, &fuser::Config::default())?.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !access.held_root.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "root verification never started");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(m.join("Work").is_dir());
    *access.hold_listings.lock() = false;
    access.resume.notify_all();
    while !access.listings.lock().unwrap().contains_key("/Work") {
        assert!(Instant::now() < deadline, "missing ordinary sibling");
        thread::sleep(Duration::from_millis(10));
    }
    session.umount_and_join()?;
    assert_eq!(access.root_continuations.load(Ordering::Relaxed), 1);
    assert_eq!(access.listings.lock().unwrap()["/"], 1);
    assert!(!access.listings.lock().unwrap().contains_key("/Former"));
    assert_eq!(access.owner_lists.load(Ordering::Relaxed), 0);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn prefetch_follows_browsing_without_contacting_shortcut_owners() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    fs::create_dir_all(home.join("mine/Work/first/second"))?;
    fs::write(home.join("mine/marker"), b"")?;
    *access.hold_listings.lock() = true;
    let mount =
        mount(home, &access, Duration::from_secs(60))?.with_delta(Duration::from_secs(30))?;
    let m = home.join("mnt");
    let state = home.join("state");
    let _stats = activity::Server::start(&state, &mount)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !activity::read(&state)?.contains("Delta: last success 2") {
        assert!(Instant::now() < deadline, "no successful baseline");
        thread::sleep(Duration::from_millis(10));
    }
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    let wait = |path: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !access.listings.lock().unwrap().contains_key(path) {
            assert!(Instant::now() < deadline, "missing {path}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    wait("/");
    // A lookup racing the mount request must share its result and leave
    // sibling warmup intact even though nobody enumerates the root.
    let lookup = thread::spawn({
        let marker = m.join("marker");
        move || marker.metadata()
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !activity::read(&state)?.contains("foreground joins: 1") {
        assert!(
            Instant::now() < deadline,
            "lookup did not join the root flight"
        );
    }
    *access.hold_listings.lock() = false;
    access.resume.notify_all();
    lookup.join().unwrap()?;
    wait("/Work");
    assert!(!access.listings.lock().unwrap().contains_key("/Work/first"));
    fs::read_dir(m.join("Work"))?.collect::<std::io::Result<Vec<_>>>()?;
    wait("/Work/first");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !activity::read(&state)?.contains("Directory listings: 0 queued, 0 active") {
        assert!(Instant::now() < deadline, "listing worker did not drain");
    }
    let listings = access.listings.lock().unwrap();
    assert_eq!(listings["/"], 1);
    assert_eq!(listings["/Work"], 1);
    assert_eq!(listings["/Work/first"], 1);
    assert!(!listings.contains_key("/Work/first/second"));
    assert_eq!(access.owner_lists.load(Ordering::Relaxed), 0);
    assert_eq!(access.bytes.load(Ordering::Relaxed), 0);
    drop(listings);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn joined_lookup_retries_current_path_after_remote_replacement() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let state = home.join("state");
    let m = home.join("mnt");
    let work = home.join("mine/Work");
    fs::write(work.join("old"), b"old")?;
    let (started, ready) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    *access.child_gate.lock().unwrap() = Some((started, wait));
    let mount =
        mount(home, &access, Duration::from_secs(60))?.with_delta(Duration::from_secs(30))?;
    let _stats = activity::Server::start(&state, &mount)?;
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    ready.recv_timeout(Duration::from_secs(5))?;
    let lookup = thread::spawn(move || {
        fs::read_dir(m.join("Work"))?
            .map(|entry| entry.map(|e| e.file_name()))
            .collect::<std::io::Result<Vec<_>>>()
    });
    let deadline = Instant::now() + Duration::from_secs(4);
    while !activity::read(&state)?.contains("foreground joins: 1") {
        assert!(
            Instant::now() < deadline,
            "reader did not join child listing"
        );
    }
    fs::rename(&work, home.join("former"))?;
    fs::create_dir(&work)?;
    fs::write(work.join("current"), b"current")?;
    resume.send(())?;
    let names = lookup.join().unwrap()?;
    assert!(names.iter().any(|name| name == "current"));
    assert!(!names.iter().any(|name| name == "old"));
    assert_eq!(access.listings.lock().unwrap()["/Work"], 2);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn cached_shortcut_counts_do_not_wait_for_graph_or_override_revocation() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    for i in 0..1200 {
        File::create(home.join(format!("owner/a/{i}")))?;
    }
    fs::write(home.join("owner/a/data"), "bytes")?;
    let ttl = Duration::from_millis(250);
    let mount = mount(home, &access, ttl)?.with_delta(Duration::from_secs(30))?;
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    let count = |path: &str| -> std::io::Result<usize> {
        Ok(fs::read_dir(m.join(path))?
            .collect::<std::io::Result<Vec<_>>>()?
            .len())
    };
    assert_eq!(count("Projects")?, 1202);
    File::create(home.join("owner/a/added"))?;
    let block = || {
        let (started, ready) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        *access.owner_gate.lock().unwrap() = Some((started, wait));
        (ready, resume)
    };
    let (ready, resume) = block();
    thread::sleep(ttl);
    let mut scan = fs::read_dir(m.join("Projects"))?;
    scan.next().unwrap()?;
    ready.recv_timeout(Duration::from_secs(2))?;
    // A second alias, child attributes and the hidden-file probe all use
    // the same snapshot while its owner is still blocked.
    assert_eq!(count("Work/Reports")?, 1202);
    assert_eq!(m.join("Projects/data").metadata()?.len(), 5);
    assert!(!m.join("Projects/.hidden").try_exists()?);
    assert_eq!(access.owner_lists.load(Ordering::Relaxed), 2);
    resume.send(())?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while count("Projects")? != 1203 {
        assert!(Instant::now() < deadline, "owner refresh did not publish");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(scan.collect::<std::io::Result<Vec<_>>>()?.len(), 1201);

    let (ready, resume) = block();
    thread::sleep(ttl);
    assert_eq!(count("Projects")?, 1203);
    ready.recv_timeout(Duration::from_secs(2))?;
    access.revoked.store(true, Ordering::Release);
    assert_eq!(
        fs::read(m.join("Projects/data"))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EACCES)
    );
    assert_eq!(access.bytes.load(Ordering::Relaxed), 0);
    resume.send(())?;
    // A late pre-revocation result must not make cached names visible again.
    assert!(count("Work/Reports").is_err());
    assert!(count("Projects").is_err());
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn scoped_delta_reuses_nested_counts_across_remounts_and_rechecks_changes() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    access.scoped.store(true, Ordering::Release);
    let ttl = Duration::from_millis(400);
    let start = || -> Result<_> {
        let mount = mount(home, &access, ttl)?.with_delta(Duration::from_secs(30))?;
        Ok(fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?)
    };
    let count = |path: &str| -> std::io::Result<usize> {
        Ok(fs::read_dir(m.join(path))?
            .collect::<std::io::Result<Vec<_>>>()?
            .len())
    };
    let db = || rusqlite::Connection::open(home.join("state/index.sqlite"));
    let saved = || {
        db()?.query_row("SELECT count(*) FROM shared_listings", [], |r| {
            r.get::<_, i64>(0)
        })
    };
    let gate = || {
        let (started, ready) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        *access.delta_gate.lock().unwrap() = Some((started, wait));
        (ready, resume)
    };
    for i in 0..2860 {
        File::create(home.join(format!("owner/a/nested/{i}")))?;
    }
    let session = start()?;
    assert_eq!(count("Projects/nested")?, 2861);
    assert_eq!(count("Work/Reports/nested")?, 2861);
    session.umount_and_join()?;
    assert_eq!(saved()?, 2);
    assert_eq!(access.owner_lists.load(Ordering::Acquire), 2);
    assert_eq!(access.baselines.load(Ordering::Acquire), 1);
    assert!(
        !db()?
            .prepare("SELECT 1 FROM members WHERE name='notes'")?
            .exists([])?
    );

    // The root and nested snapshots are older than the former five-minute
    // cutoff. Neither alias should wait for Graph after remounting.
    assert_eq!(
        db()?.execute(
            "UPDATE shared_listings SET checked=unixepoch()-600,listed=unixepoch()-600",
            [],
        )?,
        2
    );
    let (ready, resume) = gate();
    let session = start()?;
    let began = Instant::now();
    assert_eq!(count("Projects")?, 1);
    ready.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(count("Projects/nested")?, 2861);
    assert_eq!(count("Work/Reports/nested")?, 2861);
    eprintln!(
        "Restored shared root and two 2,861-entry counts with delta blocked: {:?}",
        began.elapsed()
    );
    assert!(began.elapsed() < Duration::from_secs(2));
    resume.send(())?;
    thread::sleep(ttl + Duration::from_millis(50));
    assert_eq!(access.polls.load(Ordering::Acquire), 2);
    assert_eq!(access.baselines.load(Ordering::Acquire), 1);
    assert_eq!(access.owner_lists.load(Ordering::Acquire), 2);

    // One change affects the generation of every listing under the share,
    // including a nested folder reached via an alternate alias.
    File::create(home.join("owner/a/nested/added"))?;
    access.generation.fetch_add(1, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(4);
    while count("Work/Reports/nested")? != 2862 {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(access.owner_lists.load(Ordering::Acquire), 4);
    let (ready, resume) = gate();
    thread::sleep(ttl + Duration::from_millis(50));
    assert_eq!(count("Projects/nested")?, 2862);
    ready.recv_timeout(Duration::from_secs(2))?;
    access.revoked.store(true, Ordering::Release);
    resume.send(())?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while saved()? != 0 {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(count("Projects/nested").is_err());
    session.umount_and_join()?;
    let session = start()?;
    assert!(count("Work/Reports").is_err());
    session.umount_and_join()?;
    assert_eq!(access.bytes.load(Ordering::Acquire), 0);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn serial_counts_of_eight_idle_shares_do_not_wait_for_delta() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    access.scoped.store(true, Ordering::Release);
    for i in 0..8 {
        let name = format!("share{i}");
        access.add(&format!("/{name}"), &format!("alias{i}"), &name);
        fs::create_dir(home.join("owner").join(&name))?;
        fs::write(home.join("owner").join(name).join("file"), "content")?;
    }
    let start = || -> Result<_> {
        let mount =
            mount(home, &access, Duration::from_secs(15))?.with_delta(Duration::from_secs(30))?;
        Ok(fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?)
    };
    let count = |i| -> Result<()> {
        let items =
            fs::read_dir(m.join(format!("share{i}")))?.collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(items.len(), 1);
        Ok(())
    };
    let session = start()?;
    for i in 0..8 {
        count(i)?;
    }
    session.umount_and_join()?;
    let db = rusqlite::Connection::open(home.join("state/index.sqlite"))?;
    assert_eq!(
        db.execute(
            "UPDATE shared_listings SET checked=unixepoch()-420,listed=unixepoch()-420",
            [],
        )?,
        8
    );
    let (started, ready) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    *access.delta_gate.lock().unwrap() = Some((started, wait));
    let session = start()?;
    let began = Instant::now();
    count(0)?;
    ready.recv_timeout(Duration::from_secs(2))?;
    for i in 1..8 {
        count(i)?;
    }
    eprintln!(
        "Eight seven-minute-old counts with delta blocked: {:?}",
        began.elapsed()
    );
    assert!(began.elapsed() < Duration::from_secs(2));
    resume.send(())?;
    // All checks must still run, and a quiet delta should renew each
    // snapshot without fetching any children again.
    let deadline = Instant::now() + Duration::from_secs(5);
    while db.query_row(
        "SELECT count(*) FROM shared_listings WHERE checked >= unixepoch()-60",
        [],
        |r| r.get::<_, i64>(0),
    )? != 8
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    session.umount_and_join()?;
    assert_eq!(access.polls.load(Ordering::Acquire), 16);
    assert_eq!(access.owner_lists.load(Ordering::Acquire), 8);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shared_disk_snapshots_respect_retention_exact_folder_ids_and_zero_ttl() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    access.scoped.store(true, Ordering::Release);
    let start = |ttl| -> Result<_> {
        let mount = mount(home, &access, ttl)?.with_delta(Duration::from_secs(30))?;
        Ok(fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?)
    };
    let db = || rusqlite::Connection::open(home.join("state/index.sqlite"));
    let ttl = Duration::from_secs(15);
    let session = start(ttl)?;
    assert!(m.join("Projects/nested/notes").is_file());
    session.umount_and_join()?;
    // Replace a nested directory while retaining a disk snapshot from a
    // different ID at the very same path.
    db()?.execute(
        "UPDATE shared_listings SET folder='previous-id' WHERE path='/nested'",
        [],
    )?;
    fs::remove_file(home.join("owner/a/nested/notes"))?;
    let session = start(ttl)?;
    assert!(!m.join("Projects/nested/notes").try_exists()?);
    session.umount_and_join()?;
    assert_eq!(access.owner_lists.load(Ordering::Acquire), 3);

    // Snapshots past the disk retention period are pruned before browsing.
    db()?.execute(
        "UPDATE shared_listings SET checked=unixepoch()-90000,listed=unixepoch()-90000",
        [],
    )?;
    access.revoked.store(true, Ordering::Release);
    let session = start(ttl)?;
    assert_eq!(
        m.join("Projects/nested")
            .metadata()
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EACCES)
    );
    session.umount_and_join()?;
    assert!(!db()?.prepare("SELECT 1 FROM shared_listings")?.exists([])?);

    access.revoked.store(false, Ordering::Release);
    let session = start(ttl)?;
    assert!(m.join("Projects/nested").is_dir());
    session.umount_and_join()?;
    let polls = access.polls.load(Ordering::Acquire);
    access.revoked.store(true, Ordering::Release);
    let session = start(Duration::ZERO)?;
    assert_eq!(
        m.join("Projects/nested")
            .metadata()
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EACCES)
    );
    session.umount_and_join()?;
    assert_eq!(access.polls.load(Ordering::Acquire), polls);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shared_mutations_cannot_restore_a_pre_save_listing() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    access.scoped.store(true, Ordering::Release);
    let start = || -> Result<_> {
        let drive = Drives {
            mine: Local(home.join("mine")),
            owner: Local(home.join("owner")),
            access: access.clone(),
        };
        let mount = Mount::new(
            Box::new(drive),
            Cache::open(&home.join("state"), 1 << 20)?,
            true,
            Duration::from_secs(15),
        )?
        .with_shared_folders(true)?
        .with_delta(Duration::from_secs(30))?;
        Ok(fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?)
    };
    let session = start()?;
    let file = m.join("Projects/nested/notes");
    assert!(file.is_file());
    fs::write(&file, "new")?;
    session.umount_and_join()?;
    assert_eq!(fs::read(home.join("owner/a/nested/notes"))?, b"new");
    let db = rusqlite::Connection::open(home.join("state/index.sqlite"))?;
    assert!(
        !db.prepare("SELECT 1 FROM shared_listings WHERE path='/nested'")?
            .exists([])?
    );
    drop(db);
    // Simulate Graph returning no changes yet. The saved directory still
    // needs a new listing, even when reached through a different alias.
    let session = start()?;
    assert_eq!(m.join("Work/Reports/nested/notes").metadata()?.len(), 3);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn invalid_shared_root_is_cooled_down_without_hiding_other_shares() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    access.add("/Broken", "ref3", "b");
    access.bad_root.store(true, Ordering::Release);
    let mount =
        mount(home, &access, Duration::from_secs(15))?.with_delta(Duration::from_secs(30))?;
    let m = home.join("mnt");
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    for _ in 0..3 {
        let err = fs::read_dir(m.join("Broken"))
            .and_then(|mut d| d.next().transpose())
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }
    assert_eq!(access.owner_lists.load(Ordering::Acquire), 1);
    assert!(m.join("Projects/nested/notes").is_file());
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn remount_browses_expired_listings_while_graph_is_blocked() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    let remote = home.join("mine/large");
    fs::create_dir(&remote)?;
    for i in 0..2860 {
        File::create(remote.join(format!("{i:04}")))?;
    }
    for i in 0..25 {
        let sub = home.join(format!("mine/sub{i}"));
        fs::create_dir(&sub)?;
        for child in 0..i {
            File::create(sub.join(child.to_string()))?;
        }
    }
    let count_children = || -> Result<()> {
        for i in 0..25 {
            let entries =
                fs::read_dir(m.join(format!("sub{i}")))?.collect::<std::io::Result<Vec<_>>>()?;
            assert_eq!(entries.len(), i);
        }
        Ok(())
    };
    let count = || -> Result<usize> {
        Ok(fs::read_dir(m.join("large"))?
            .collect::<std::io::Result<Vec<_>>>()?
            .len())
    };
    let start = || -> Result<_> {
        let fs =
            mount(home, &access, Duration::from_secs(15))?.with_delta(Duration::from_secs(6))?;
        let stats = activity::Server::start(&home.join("state"), &fs)?;
        let session = fuser::Session::new(fs, &m, &fuser::Config::default())?.spawn()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !activity::read(&home.join("state"))?.contains("Delta: last success 2") {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        Ok((session, stats))
    };
    let (session, stats) = start()?;
    assert_eq!(count()?, 2860);
    count_children()?;
    let link = fs::read_link(m.join("Projects"))?;
    session.umount_and_join()?;
    drop(stats);
    let db = rusqlite::Connection::open(home.join("state/index.sqlite"))?;
    db.execute(
        "UPDATE directories SET checked=CASE path WHEN '/' THEN 1 ELSE -1 END",
        [],
    )?;
    drop(db);
    File::create(remote.join("new"))?;
    access.listings.lock().unwrap().clear();
    *access.hold_listings.lock() = true;
    access.revoked.store(true, Ordering::Release);
    let (session, _stats) = start()?;
    let began = Instant::now();
    let mut scan = fs::read_dir(m.join("large"))?;
    assert!(scan.next().transpose()?.is_some());
    assert_eq!(count()?, 2860);
    assert!(m.join("large/0100").metadata()?.is_file());
    assert_eq!(fs::read_link(m.join("Projects"))?, link);
    assert!(
        fs::read_dir(m.join("Projects"))
            .and_then(|mut d| d.next().transpose())
            .is_err()
    );
    eprintln!("Remount with Graph blocked: {:?}", began.elapsed());
    let start_counts = Instant::now();
    count_children()?;
    eprintln!("25 cached subfolder counts: {:?}", start_counts.elapsed());
    access.revoked.store(false, Ordering::Release);
    assert!(m.join("Projects/nested").is_dir());
    assert!(began.elapsed() < Duration::from_secs(3));
    // The old root response is still in flight. Commit a newer file delta
    // before releasing it. No foreground lookup should be needed to do so.
    assert!(access.held_root.load(Ordering::Acquire));
    File::create(home.join("mine/added"))?;
    let item = Local(home.join("mine")).list("/")?.remove("added").unwrap();
    access.changes.lock().unwrap().push(Change {
        id: item.version.as_ref().unwrap().id.clone(),
        file: Some(item),
        parent: Some("root".into()),
        name: Some("added".into()),
        deleted: false,
    });
    let db = rusqlite::Connection::open_with_flags(
        home.join("state/index.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let mut added = db.prepare("SELECT 1 FROM members WHERE parent='/' AND name='added'")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !added.exists([])? {
        assert!(Instant::now() < deadline, "delta blocked behind listing");
        thread::sleep(Duration::from_millis(20));
    }
    *access.hold_listings.lock() = false;
    access.resume.notify_all();
    let deadline = Instant::now() + Duration::from_secs(5);
    while count()? != 2861 {
        assert!(Instant::now() < deadline, "refresh did not publish");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(scan.collect::<std::io::Result<Vec<_>>>()?.len(), 2859);
    assert_eq!(access.listings.lock().unwrap()["/large"], 1);
    assert!(added.exists([])?, "late listing undid the delta");
    assert_eq!(access.bytes.load(Ordering::Relaxed), 0);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shared_download_history_counts_delivered_bytes_per_handle() -> Result<()> {
    use std::{io::Read, os::unix::net::UnixStream};
    for ttl in [Duration::from_secs(15), Duration::ZERO] {
        let (tmp, access) = fixture()?;
        let home = tmp.path();
        let state = home.join("state");
        let m = home.join("mnt");
        let mount = mount(home, &access, ttl)?;
        let _stats = activity::Server::start(&state, &mount)?;
        let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
        let db = rusqlite::Connection::open(state.join("index.sqlite"))?;
        let downloads = || -> Result<Vec<String>> {
            Ok(db
                .prepare("SELECT path FROM sync_history WHERE operation='download' AND at>0")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?)
        };
        let path = m.join("Projects/nested/notes");
        let first = File::open(&path)?;
        let other = File::open(&path)?;
        *access.block.lock() = true;
        let reader = thread::spawn(move || -> Result<File> {
            first.read_exact_at(&mut [0; 5], 0)?;
            Ok(first)
        });
        let deadline = Instant::now() + Duration::from_secs(4);
        let live = loop {
            let mut stream = UnixStream::connect(state.join("transfers.sock"))?;
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            let mut data = String::new();
            stream.read_to_string(&mut data)?;
            let rows: Vec<serde_json::Value> = serde_json::from_str(&data)?;
            if !rows.is_empty() || Instant::now() >= deadline {
                break rows;
            }
        };
        *access.block.lock() = false;
        access.resume.notify_all();
        let first = reader.join().unwrap()?;
        assert_eq!(live.len(), 1);
        assert_eq!(live[0]["path"], "/Projects/nested/notes");
        assert_eq!(live[0]["upload"], false);
        // With buffering, the first request covers the whole file. With
        // zero TTL, complementary reads on separate handles remain partial.
        let mut tail = [0; 8];
        other.read_exact_at(&mut tail, 5)?;
        assert_eq!(&tail, b"'s bytes");
        let partials = || {
            db.query_row(
            "SELECT count(*) FROM sync_history WHERE operation='partial' AND path='/Projects/nested/notes' AND size=13",
            [], |r| r.get::<_, i64>(0))
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while if ttl.is_zero() {
            partials()? == 0
        } else {
            downloads()?.is_empty()
        } {
            if Instant::now() >= deadline {
                bail!("missing shared read history");
            }
            thread::sleep(Duration::from_millis(10));
        }
        if ttl.is_zero() {
            assert_eq!(partials()?, 1);
            assert!(downloads()?.is_empty());
        } else {
            assert_eq!(partials()?, 0);
        }
        first.read_exact_at(&mut tail, 5)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while downloads()?.is_empty() {
            if Instant::now() >= deadline {
                bail!("missing shared download with reader open");
            }
            thread::sleep(Duration::from_millis(10));
        }
        first.read_exact_at(&mut [0; 13], 0)?;
        drop((first, other));
        session.umount_and_join()?;
        assert_eq!(downloads()?, ["/Projects/nested/notes"]);
        assert_eq!(
            db.query_row(
                "SELECT read_bytes,retrieved FROM sync_history WHERE operation='download'",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            )?,
            (if ttl.is_zero() { 13 } else { 5 }, 13)
        );
        assert_eq!(partials()?, 0);
    }
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn sequential_sidecar_probes_only_fetch_the_prefix() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    let data = vec![b'x'; 15 * 1024];
    for i in 0..8 {
        fs::write(home.join(format!("owner/a/{i}.sidecar")), &data)?;
    }
    let mount = mount(home, &access, Duration::from_secs(15))?;
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    let dir = m.join("Projects");
    let entries = fs::read_dir(&dir)?.collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(entries.len(), 9);
    drop(entries);
    assert_eq!(access.bytes.load(Ordering::Relaxed), 0);
    let mut prefix = [0; 4096];
    for i in 0..8 {
        let file = File::open(dir.join(format!("{i}.sidecar")))?;
        file.read_exact_at(&mut prefix, 0)?;
        assert_eq!(prefix, data[..4096]);
    }
    assert_eq!(access.bytes.load(Ordering::Relaxed), 8 * 4096);
    assert_eq!(access.owner_lists.load(Ordering::Relaxed), 1);
    let file = File::open(dir.join("0.sidecar"))?;
    file.read_exact_at(&mut prefix, 0)?;
    file.read_exact_at(&mut prefix, 4096)?;
    assert_eq!(access.bytes.load(Ordering::Relaxed), 7 * 4096 + data.len());
    drop(file);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn aggressive_video_retries_on_the_same_open_after_reconnect() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    let content = vec![42; 400_000];
    fs::write(home.join("mine/clip.mp4"), &content)?;
    let open = |mode| {
        let fs = mount_videos(home, &access, Duration::from_secs(60), mode)?;
        Ok::<_, anyhow::Error>(fuser::Session::new(fs, &m, &fuser::Config::default())?.spawn()?)
    };
    let seed = open(VideoDownloads::Conservative)?;
    let mut header = [0; 8];
    File::open(m.join("clip.mp4"))?.read_exact_at(&mut header, 0)?;
    seed.umount_and_join()?;
    let before = access.bytes.load(Ordering::Relaxed);
    assert!(before < content.len());
    let session = open(VideoDownloads::Aggressive)?;
    let player = File::open(m.join("clip.mp4"))?;
    access.disconnected.store(true, Ordering::Relaxed);
    player.read_exact_at(&mut header, 0)?;
    assert_eq!(access.bytes.load(Ordering::Relaxed), before);
    access.disconnected.store(false, Ordering::Relaxed);
    player.read_exact_at(&mut header, 0)?;
    assert_eq!(header, content[..8]);
    assert_eq!(access.bytes.load(Ordering::Relaxed), content.len());
    drop(player);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn overlapping_video_open_retries_after_space_recovers() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    fs::write(home.join("mine/clip.mp4"), vec![42; 400_000])?;
    access.video_space_failure.store(true, Ordering::Relaxed);
    let fs = mount(home, &access, Duration::from_secs(60))?;
    let session = fuser::Session::new(fs, &m, &fuser::Config::default())?.spawn()?;
    let path = m.join("clip.mp4");
    let first = File::open(&path)?;
    let mut tail = [0; 8];
    first.read_exact_at(&mut tail, 399_992)?;
    assert!(access.bytes.load(Ordering::Relaxed) < 400_000);
    File::open(path)?.read_exact_at(&mut tail, 399_992)?;
    assert_eq!(access.bytes.load(Ordering::Relaxed), 400_000);
    assert_eq!(tail, [42; 8]);
    drop(first);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn interrupted_shared_video_retries_with_ranges_on_the_same_handle() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    fs::write(home.join("owner/a/clip.MTS"), vec![42; 400_000])?;
    access.reset_video.store(true, Ordering::Relaxed);
    let session = writable(home, &access, false)?;
    let file = File::open(home.join("mnt/Projects/clip.MTS"))?;
    let mut header = [0; 8];
    assert!(file.read_at(&mut header, 0).is_err());
    file.read_exact_at(&mut header, 0)?;
    assert_eq!(header, [42; 8]);
    assert_eq!(access.full.load(Ordering::Relaxed), 1);
    assert_eq!(access.bytes.load(Ordering::Relaxed), 65536);
    drop(file);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shared_video_history_counts_full_response_to_gap_request() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    fs::write(home.join("owner/a/clip.MTS"), vec![42; 50_000])?;
    access.video_space_failure.store(true, Ordering::Relaxed);
    let session = writable(home, &access, false)?;
    let path = home.join("mnt/Projects/clip.MTS");
    File::open(&path)?.read_exact_at(&mut [0; 8], 0)?;
    assert_eq!(access.bytes.load(Ordering::Relaxed), 4096);
    access.ignore_range.store(true, Ordering::Relaxed);
    File::open(path)?.read_exact_at(&mut [0; 8], 0)?;
    assert_eq!(access.bytes.load(Ordering::Relaxed), 54096);
    session.umount_and_join()?;
    let db = rusqlite::Connection::open(home.join("state/index.sqlite"))?;
    let retrieved: i64 = db.query_row(
        "SELECT retrieved FROM sync_history WHERE operation='download'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(retrieved, 50000);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn writes_expire_readers_under_overlapping_shortcuts() -> Result<()> {
    for (read, write) in [("Projects/nested", "Nested"), ("Nested", "Projects/nested")] {
        let (tmp, access) = fixture()?;
        let home = tmp.path();
        access.add("/Nested", "ref3", "a/nested");
        let session = writable(home, &access, false)?;
        let path = home.join("mnt").join(read).join("notes");
        let reader = File::open(&path)?;
        let mut buf = [0; 4];
        reader.read_exact_at(&mut buf, 0)?;
        assert_eq!(&buf, b"owne");
        fs::write(home.join("mnt").join(write).join("notes"), "changed")?;
        assert!(reader.read_at(&mut buf, 0).is_err());
        drop(reader);
        assert_eq!(fs::read(path)?, b"changed");
        session.umount_and_join()?;
    }
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shared_video_survives_unrelated_writes() -> Result<()> {
    for destination in ["Second", "Projects"] {
        let (tmp, access) = fixture()?;
        let home = tmp.path();
        access.add("/Second", "ref3", "b");
        fs::write(home.join("owner/a/clip.MTS"), vec![42; 400_000])?;
        let session = writable(home, &access, false)?;
        let (started, wait) = mpsc::channel();
        let (resume, gate) = mpsc::channel();
        *access.video_gate.lock().unwrap() = Some((started, gate));
        let file = File::open(home.join("mnt/Projects/clip.MTS"))?;
        let reader = thread::spawn(move || {
            let mut header = [0; 8];
            file.read_exact_at(&mut header, 0).map(|_| header)
        });
        wait.recv_timeout(Duration::from_secs(5))?;
        fs::write(home.join("mnt").join(destination).join("new"), "unrelated")?;
        resume.send(())?;
        assert_eq!(reader.join().unwrap()?, [42; 8]);
        assert_eq!(access.full.load(Ordering::Relaxed), 1);
        assert_eq!(
            access.verified_files.load(Ordering::Relaxed),
            usize::from(destination == "Projects")
        );
        session.umount_and_join()?;
    }
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn rejected_writer_invalidates_cached_shared_bytes() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let session = writable(home, &access, false)?;
    let path = home.join("mnt/Projects/nested/notes");
    let reader = File::open(&path)?;
    let mut buf = [0; 4];
    reader.read_exact_at(&mut buf, 0)?;
    access.replace_before_write.store(true, Ordering::Relaxed);
    // Linux may retry open after ESTALE and resolve the replacement.
    drop(File::options().write(true).open(path));
    assert!(!access.replace_before_write.load(Ordering::Relaxed));
    assert!(reader.read_at(&mut buf, 0).is_err());
    drop(reader);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn video_download_modes_for_probes_and_players() -> Result<()> {
    const TEST: &str = "video_download_modes_for_probes_and_players";
    use VideoDownloads::*;
    let content: Vec<_> = (0..400_000).map(|n| (n % 251) as u8).collect();
    if let Some(path) = std::env::var_os("ONEDRIVE_TEST_VIDEO_PROBE") {
        let mut header = [0; 4096];
        File::open(path)?.read_exact_at(&mut header, 0)?;
        assert_eq!(header, content[..4096]);
        return Ok(());
    }
    for mode in [Conservative, Balanced, Aggressive] {
        let (tmp, access) = fixture()?;
        let home = tmp.path();
        let m = home.join("mnt");
        fs::write(home.join("mine/clip.mp4"), &content)?;
        fs::write(home.join("owner/a/clip.MTS"), &content)?;
        // Exercise the real FUSE PID lookup without depending on installed codecs.
        let probe = home.join("gst-video-thumbnailer");
        fs::copy(std::env::current_exe()?, &probe)?;
        let fs = mount_videos(home, &access, Duration::from_secs(60), mode)?;
        let session = fuser::Session::new(fs, &m, &fuser::Config::default())?.spawn()?;
        for path in ["clip.mp4", "Projects/clip.MTS"] {
            let path = m.join(path);
            let player = File::open(&path)?;
            let before = access.bytes.load(Ordering::Relaxed);
            let full = access.full.load(Ordering::Relaxed);
            for _ in 0..2 {
                let output = std::process::Command::new(&probe)
                    .args(["--ignored", "--exact", TEST])
                    .env("ONEDRIVE_TEST_VIDEO_PROBE", &path)
                    .output()?;
                assert!(output.status.success(), "{output:?}");
                assert_eq!(
                    access.full.load(Ordering::Relaxed) - full,
                    usize::from(mode == Aggressive)
                );
                if mode != Aggressive {
                    assert!(
                        (4096..=16384).contains(&(access.bytes.load(Ordering::Relaxed) - before))
                    );
                }
            }
            let mut header = [0; 8];
            if mode == Balanced {
                if path == m.join("clip.mp4") {
                    access.disconnect_on_range.store(true, Ordering::Relaxed);
                    player.read_exact_at(&mut header, 0)?;
                    assert!(access.disconnected.load(Ordering::Relaxed));
                    assert_eq!(header, content[..8]);
                }
                access.disconnected.store(true, Ordering::Relaxed);
                player.read_exact_at(&mut header, 0)?;
                assert_eq!(header, content[..8]);
                assert!(access.bytes.load(Ordering::Relaxed) - before <= 16384);
                access.disconnected.store(false, Ordering::Relaxed);
            }
            player.read_exact_at(&mut header, 0)?;
            assert_eq!(header, content[..8]);
            let ranged = access.bytes.load(Ordering::Relaxed) - before;
            match mode {
                Conservative => assert!((4096..=16384).contains(&ranged)),
                Balanced => assert_eq!(ranged, content.len()),
                Aggressive => assert_eq!(ranged, 0),
            }
            assert_eq!(fs::read(path)?, content);
            assert_eq!(
                access.bytes.load(Ordering::Relaxed) - before,
                if mode == Aggressive { 0 } else { content.len() }
            );
            assert_eq!(
                access.full.load(Ordering::Relaxed) - full,
                usize::from(mode == Aggressive)
            );
        }
        session.umount_and_join()?;
    }
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shared_video_reopens_after_space_failure_even_on_a_buffered_hit() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    fs::write(home.join("owner/a/clip.MTS"), vec![42; 400_000])?;
    access.video_space_failure.store(true, Ordering::Relaxed);
    let fs = mount(home, &access, Duration::from_secs(60))?;
    let session = fuser::Session::new(fs, &m, &fuser::Config::default())?.spawn()?;
    let path = m.join("Projects/clip.MTS");
    let mut header = [0; 8];
    let first = File::open(&path)?;
    first.read_exact_at(&mut header, 0)?;
    first.read_exact_at(&mut header, 0)?;
    assert_eq!(access.bytes.load(Ordering::Relaxed), 65536);
    drop(first);
    File::open(path)?.read_exact_at(&mut header, 0)?;
    assert_eq!(header, [42; 8]);
    assert_eq!(access.bytes.load(Ordering::Relaxed), 400_000);
    assert_eq!(access.full.load(Ordering::Relaxed), 1);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn video_first_read_downloads_once_and_photos_stay_ranged() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    let content: Vec<_> = (0..400_000).map(|n| (n % 251) as u8).collect();
    fs::write(home.join("mine/clip.mp4"), &content)?;
    fs::write(home.join("owner/a/clip.MTS"), &content)?;
    fs::write(home.join("owner/a/photo.JPG"), &content)?;
    for pass in 0..2 {
        let fs = mount(home, &access, Duration::from_secs(60))?;
        let session = fuser::Session::new(fs, &m, &fuser::Config::default())?.spawn()?;
        for (index, path) in ["clip.mp4", "Projects/clip.MTS"].iter().enumerate() {
            let file = File::open(m.join(path))?;
            assert_eq!(
                access.full.load(Ordering::Relaxed),
                if pass == 0 { index } else { 2 }
            );
            let mut bytes = [0; 8];
            file.read_exact_at(&mut bytes, 399_992)?;
            assert_eq!(bytes, content[399_992..]);
            assert_eq!(
                access.full.load(Ordering::Relaxed),
                if pass == 0 { index + 1 } else { 2 }
            );
            file.read_exact_at(&mut bytes, 0)?;
            assert_eq!(bytes, content[..8]);
            assert_eq!(fs::read(m.join(path))?, content);
        }
        File::open(m.join("Projects/photo.JPG"))?.read_exact_at(&mut [0; 8], 0)?;
        assert_eq!(access.bytes.load(Ordering::Relaxed), 65536);
        session.umount_and_join()?;
    }
    assert_eq!(access.full.load(Ordering::Relaxed), 2);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn cancelling_writer_does_not_cancel_an_admitted_reader() -> Result<()> {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
    };
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let state = home.join("state");
    let m = home.join("mnt");
    fs::write(home.join("mine/clip.mp4"), vec![42; 400_000])?;
    let drive = Mount::new(
        Box::new(Drives {
            mine: Local(home.join("mine")),
            owner: Local(home.join("owner")),
            access: access.clone(),
        }),
        Cache::open(&state, 1 << 20)?,
        true,
        Duration::from_secs(60),
    )?;
    let _stats = activity::Server::start(&state, &drive)?;
    let session = fuser::Session::new(drive, &m, &fuser::Config::default())?.spawn()?;
    let file = File::open(m.join("clip.mp4"))?;
    *access.block.lock() = true;
    let reader = thread::spawn(move || file.read_at(&mut [0; 8], 0));
    let next = |exclude: &str| -> Result<String> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let stream = UnixStream::connect(state.join("transfers.sock"))?;
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            let rows: Vec<serde_json::Value> = serde_json::from_reader(stream)?;
            if let Some(id) = rows
                .iter()
                .filter_map(|r| r["download_id"].as_str())
                .find(|id| *id != exclude)
            {
                return Ok(id.into());
            }
            anyhow::ensure!(Instant::now() < deadline, "missing transfer");
        }
    };
    let first = next("")?;
    let writer = thread::spawn(move || {
        File::options()
            .read(true)
            .write(true)
            .open(m.join("clip.mp4"))
    });
    let second = next(&first)?;
    let mut cancel = UnixStream::connect(state.join("cancel-download.sock"))?;
    cancel.set_read_timeout(Some(Duration::from_secs(2)))?;
    cancel.write_all(second.as_bytes())?;
    let mut ack = [0];
    cancel.read_exact(&mut ack)?;
    assert_eq!(ack, [1]);
    assert_eq!(
        writer.join().unwrap().unwrap_err().raw_os_error(),
        Some(libc::ECANCELED)
    );
    *access.block.lock() = false;
    assert_eq!(reader.join().unwrap()?, 8);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn replacement_preserves_ranged_reader_without_offering_cancel() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let state = home.join("state");
    let m = home.join("mnt");
    fs::write(home.join("mine/clip.mp4"), b"original")?;
    fs::write(home.join("mine/mine-temp"), b"updated")?;
    let drive = Mount::new(
        Box::new(Drives {
            mine: Local(home.join("mine")),
            owner: Local(home.join("owner")),
            access: access.clone(),
        }),
        Cache::open(&state, 1 << 20)?,
        true,
        Duration::from_secs(60),
    )?;
    let _stats = activity::Server::start(&state, &drive)?;
    let session = fuser::Session::new(drive, &m, &fuser::Config::default())?.spawn()?;
    let old = File::open(m.join("clip.mp4"))?;
    *access.block.lock() = true;
    let writer = thread::spawn(move || fs::rename(m.join("mine-temp"), m.join("clip.mp4")));
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let stream = std::os::unix::net::UnixStream::connect(state.join("transfers.sock"))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let rows: Vec<serde_json::Value> = serde_json::from_reader(stream)?;
        if let Some(row) = rows.first() {
            assert!(row["download_id"].is_null() && row["full_download_ms"].is_null());
            break;
        }
        assert!(Instant::now() < deadline);
    }
    *access.block.lock() = false;
    writer.join().unwrap()?;
    let mut buf = [0; 8];
    old.read_exact_at(&mut buf, 0)?;
    assert_eq!(&buf, b"original");
    assert_eq!(fs::read(home.join("mine/clip.mp4"))?, b"updated");
    drop(old);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn cancel_active_video_and_retry_without_publishing_incomplete_content() -> Result<()> {
    check_cancel(false)?;
    check_cancel(true)
}

fn check_cancel(write: bool) -> Result<()> {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
    };
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let state = home.join("state");
    let m = home.join("mnt");
    let content = vec![42; 5 << 20];
    fs::write(home.join("mine/clip.mp4"), &content)?;
    fs::write(home.join("owner/a/clip.MTS"), &content)?;
    let fs = Mount::new(
        Box::new(Drives {
            mine: Local(home.join("mine")),
            owner: Local(home.join("owner")),
            access: access.clone(),
        }),
        Cache::open(&state, 16 << 20)?,
        write,
        Duration::from_secs(60),
    )?
    .with_shared_folders(true)?;
    let _stats = activity::Server::start(&state, &fs)?;
    let session = fuser::Session::new(fs, &m, &fuser::Config::default())?.spawn()?;
    for path in ["clip.mp4", "Projects/clip.MTS"] {
        *access.block.lock() = true;
        let file = m.join(path);
        let reader = thread::spawn(move || {
            File::options()
                .read(true)
                .write(write)
                .open(file)?
                .read_at(&mut [0; 8], 0)
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        let id = loop {
            let stream = UnixStream::connect(state.join("transfers.sock"))?;
            stream.set_read_timeout(Some(Duration::from_secs(2)))?;
            let rows: Vec<serde_json::Value> = serde_json::from_reader(stream)?;
            if let Some(id) = rows.first().and_then(|row| row["download_id"].as_str()) {
                break id.to_owned();
            }
            assert!(Instant::now() < deadline);
        };
        let mut cancel = UnixStream::connect(state.join("cancel-download.sock"))?;
        cancel.set_read_timeout(Some(Duration::from_secs(2)))?;
        cancel.write_all(id.as_bytes())?;
        let mut ack = [0];
        cancel.read_exact(&mut ack)?;
        assert_eq!(ack, [1]);
        assert_eq!(
            reader.join().unwrap().unwrap_err().raw_os_error(),
            Some(libc::ECANCELED)
        );
        *access.block.lock() = false;
        if write {
            assert_eq!(
                File::options()
                    .read(true)
                    .write(true)
                    .open(m.join(path))
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::ECANCELED)
            );
            let other = Command::new("sh")
                .args(["-c", "cat 0<>\"$1\"", "retry"])
                .arg(m.join(path))
                .output()?;
            assert!(other.status.success());
            assert_eq!(other.stdout, content);
            continue;
        }
        // VLC probes again on another descriptor and thread after an error.
        let retry = File::open(m.join(path))?;
        assert_eq!(
            retry
                .read_at(&mut [0; 6], 32769)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ECANCELED)
        );
        // A different application can still open the file immediately.
        if path.starts_with("Projects/") {
            let other = Command::new("head")
                .args(["-c", "8"])
                .arg(m.join(path))
                .output()?;
            assert!(other.status.success());
            assert_eq!(other.stdout, content[..8]);
            // The other process verified the entire download but buffered
            // only the beginning. Seek into a disk-only range during the pause.
            let mut tail = [0; 8];
            let network_bytes = access.bytes.load(Ordering::Relaxed);
            retry.read_exact_at(&mut tail, content.len() as u64 - 8)?;
            assert_eq!(access.bytes.load(Ordering::Relaxed), network_bytes);
            assert_eq!(tail, [42; 8]);
            continue;
        }
        let other = Command::new("cat").arg(m.join(path)).output()?;
        assert!(other.status.success());
        assert_eq!(other.stdout, content);
    }
    assert_eq!(
        access.full.load(Ordering::Relaxed),
        if write { 1 } else { 2 }
    );
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shared_video_index_survives_rewind_and_reopen_until_access_failure() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    // Larger than this mount's 1 MiB budget: preserve the range fallback.
    let data: Vec<_> = (0..1_200_000).map(|i| (i % 251) as u8).collect();
    fs::write(home.join("owner/a/video.mp4"), &data)?;
    let mount = mount(home, &access, Duration::from_secs(15))?;
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    let file = File::open(m.join("Projects/video.mp4"))?;
    // VLC reads eight-byte box headers and skips the payloads in between.
    let tail = data.len() - 2987;
    let mut buf = [0; 8];
    for skip in [0, 8, 116, 124, 216, 252, 292, 337, 2979] {
        let start = tail + skip;
        file.read_exact_at(&mut buf, start as u64)?;
        assert_eq!(buf, data[start..start + buf.len()]);
    }
    assert_eq!(access.bytes.load(Ordering::Relaxed), 2987);
    drop(file);
    let file = File::open(m.join("Projects/video.mp4"))?;
    access.revoked.store(true, Ordering::Release);
    // No shortcut check or transfer on a cache hit, even after close.
    file.read_exact_at(&mut buf, (tail + 32) as u64)?;
    assert_eq!(buf, data[tail + 32..tail + 40]);
    assert_eq!(access.bytes.load(Ordering::Relaxed), 2987);
    assert_eq!(
        file.read_at(&mut buf, 0).unwrap_err().raw_os_error(),
        Some(libc::EACCES)
    );
    let err = file.read_at(&mut buf, (tail + 32) as u64).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EACCES));
    drop(file);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shared_disk_ranges_require_one_verification_per_mount() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    let data: Vec<_> = (0..400_000).map(|i| (i % 251) as u8).collect();
    let source = home.join("owner/a/movie");
    fs::write(&source, &data)?;
    let run = || -> Result<_> {
        let fs = mount(home, &access, Duration::from_secs(60))?;
        Ok(fuser::Session::new(fs, &m, &fuser::Config::default())?.spawn()?)
    };
    let path = m.join("Projects/movie");
    for expected in 0..3 {
        let session = run()?;
        for offset in [0, 130000, 0] {
            let mut bytes = [0; 4096];
            File::open(&path)?.read_exact_at(&mut bytes, offset)?;
            assert_eq!(bytes, data[offset as usize..offset as usize + bytes.len()]);
        }
        assert_eq!(access.bytes.load(Ordering::Relaxed), 2 * 65536);
        assert_eq!(access.verified_files.load(Ordering::Relaxed), expected);
        session.umount_and_join()?;
    }
    let session = run()?;
    let file = File::open(&path)?;
    access.revoked.store(true, Ordering::Release);
    assert_eq!(
        file.read_at(&mut [0; 8], 0).unwrap_err().raw_os_error(),
        Some(libc::EACCES)
    );
    drop(file);
    session.umount_and_join()?;
    access.revoked.store(false, Ordering::Release);
    let session = run()?;
    let file = File::open(&path)?;
    fs::write(home.join("owner/a/new"), b"changed")?;
    fs::rename(home.join("owner/a/new"), source)?;
    assert_eq!(
        file.read_at(&mut [0; 8], 0).unwrap_err().raw_os_error(),
        Some(libc::ESTALE)
    );
    drop(file);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn reopened_shared_range_fetches_only_the_gap_and_checks_replacements() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    let data: Vec<_> = (0..200_000).map(|i| (i % 251) as u8).collect();
    let source = home.join("owner/a/movie");
    fs::write(&source, &data)?;
    let mount = mount(home, &access, Duration::from_secs(15))?;
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    let path = m.join("Projects/movie");
    let mut buf = [0; 4096];
    let first = File::open(&path)?;
    first.read_exact_at(&mut buf, 0)?;
    first.read_exact_at(&mut buf, 67000)?;
    drop(first);
    let before = access.bytes.load(Ordering::Relaxed);
    let second = File::open(&path)?;
    second.read_exact_at(&mut buf, 65000)?;
    assert_eq!(buf, data[65000..69096]);
    assert_eq!(access.bytes.load(Ordering::Relaxed) - before, 67000 - 65536);
    second.read_exact_at(&mut buf, 65000)?;
    assert_eq!(access.bytes.load(Ordering::Relaxed) - before, 67000 - 65536);
    fs::write(home.join("owner/a/replacement"), b"changed")?;
    fs::rename(home.join("owner/a/replacement"), source)?;
    // An uncached read discovers the remote replacement. Even the old
    // handle must no longer return the previously cached prefix.
    assert!(second.read_at(&mut buf, 170000).is_err());
    assert!(second.read_at(&mut buf, 0).is_err());
    drop(second);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shared_ranges_are_reused_across_handles_and_invalidated_together() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    let data: Vec<_> = (0..400_000).map(|i| (i % 251) as u8).collect();
    fs::write(home.join("owner/a/video"), &data)?;
    let mount = mount(home, &access, Duration::from_secs(15))?;
    let _stats = activity::Server::start(&home.join("state"), &mount)?;
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    let path = m.join("Projects/video");
    let first = File::open(&path)?;
    let second = File::open(&path)?;
    let fetched = || access.bytes.load(Ordering::Relaxed);
    assert_eq!(fetched(), 0);
    let mut buf = [0; 4096];
    for i in 0..16 {
        let start = i * buf.len();
        first.read_exact_at(&mut buf, start as u64)?;
        assert_eq!(buf, data[start..start + buf.len()]);
    }
    assert_eq!(fetched(), 65536);
    assert!(activity::read(&home.join("state"))?.contains("15 buffered hits"));
    first.read_exact_at(&mut buf, 65536)?;
    assert_eq!(buf, data[65536..65536 + buf.len()]);
    assert_eq!(fetched(), 65536 + 262144);
    second.read_exact_at(&mut buf, 69632)?;
    second.read_exact_at(&mut buf, 65530)?;
    assert_eq!(buf, data[65530..65530 + buf.len()]);
    assert_eq!(fetched(), 65536 + 262144);
    assert_eq!(first.read_at(&mut buf, 399_995)?, 5);
    assert_eq!(&buf[..5], &data[399_995..]);
    assert_eq!(first.read_at(&mut buf, 400_000)?, 0);
    assert_eq!(fetched(), 65536 + 262144 + 5);
    let third = File::open(&path)?;
    third.read_exact_at(&mut buf, 0)?;
    access.revoked.store(true, Ordering::Release);
    // A missing range must check access again.
    assert_eq!(
        second.read_at(&mut buf, 340000).unwrap_err().raw_os_error(),
        Some(libc::EACCES)
    );
    // The refusal through one handle also invalidates the others' buffers.
    assert_eq!(
        third.read_at(&mut buf, 4096).unwrap_err().raw_os_error(),
        Some(libc::EACCES)
    );
    drop((first, second, third));
    session.umount_and_join()?;
    let db = rusqlite::Connection::open(home.join("state/index.sqlite"))?;
    assert!(
        !db.prepare("SELECT 1 FROM sync_history WHERE operation='download'")?
            .exists([])?
    );
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3 and python3"]
fn shared_preview_burst_does_not_block_browsing_or_download_cancelled_reads() -> Result<()> {
    preview_burst(true)
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3 and python3"]
fn ordinary_preview_burst_does_not_block_browsing_or_download_cancelled_reads() -> Result<()> {
    preview_burst(false)
}

fn preview_burst(shared: bool) -> Result<()> {
    use rustix::process::{Pid, Signal, kill_process};
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    let state = home.join("state");
    for i in 0..16 {
        fs::write(home.join(format!("mine/preview{i}")), b"x")?;
    }
    fs::write(home.join("mine/warm"), b"1234")?;
    let pictures = home.join("mine/Pictures");
    fs::create_dir(&pictures)?;
    for i in 0..2860 {
        File::create(pictures.join(i.to_string()))?;
    }
    let mount = if shared {
        mount(home, &access, Duration::ZERO)?
    } else {
        mount(home, &access, Duration::from_secs(15))?.with_delta(Duration::from_secs(30))?
    };
    let _stats = activity::Server::start(&state, &mount)?;
    let mut config = fuser::Config::default();
    config.n_threads = Some(2);
    let session = fuser::Session::new(mount, &m, &config)?.spawn()?;
    let path = |i| {
        if shared {
            m.join("Projects/nested/notes")
        } else {
            m.join(format!("preview{i}"))
        }
    };
    let warm = File::open(m.join("warm"))?;
    warm.read_exact_at(&mut [0; 1], 0)?;
    assert_eq!(fs::read_dir(m.join("Pictures"))?.count(), 2860);
    *access.block.lock() = true;
    let readers: Vec<_> = (0..15)
        .map(|i| {
            let path = path(i);
            thread::spawn(move || File::open(path)?.read_at(&mut [0], 0))
        })
        .collect();
    let wait_for = |expected: &str| -> Result<()> {
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            let stats = activity::read(&state)?;
            if stats.contains(expected) {
                return Ok(());
            }
            if Instant::now() >= until {
                bail!("Expected {expected} in {stats}");
            }
        }
    };
    // Use a caught signal in a separate reader. A fatal signal alone
    // does not reliably cause Linux to send FUSE_INTERRUPT.
    let start_preview = || {
        Command::new("python3")
            .args([
                "-I",
                "-c",
                r#"
import os, signal, sys
signal.signal(signal.SIGUSR1, lambda *_: sys.exit(0))
signal.pthread_sigmask(signal.SIG_UNBLOCK, [signal.SIGUSR1])
os.read(os.open(sys.argv[1], os.O_RDONLY), 1)
sys.exit(1)
"#,
            ])
            .arg(path(15))
            .spawn()
    };
    let mut preview = None;
    let result = (|| -> Result<_> {
        wait_for(if shared {
            "Shared reads: 6 active, 9 queued"
        } else {
            "Range reads: 6 active, 9 queued"
        })?;
        // Keep every range worker blocked until both directory requests finish.
        let (tx, rx) = mpsc::channel();
        let m = m.clone();
        thread::spawn(move || {
            let browse = || -> std::io::Result<_> {
                let start = Instant::now();
                let count = fs::read_dir(m.join("Pictures"))?
                    .collect::<std::io::Result<Vec<_>>>()?
                    .len();
                assert_eq!(count, 2860);
                eprintln!("Cached count during preview burst: {:?}", start.elapsed());
                let mut byte = [0];
                warm.read_exact_at(&mut byte, 1)?;
                assert_eq!(byte, [b'2']);
                let shared = fs::read_dir(m.join("Projects/nested"))?.next().unwrap()?;
                Ok((
                    shared.metadata()?.len(),
                    fs::read_dir(m.join("Work"))?.count(),
                ))
            };
            let _ = tx.send(browse());
        });
        let listing = rx.recv_timeout(Duration::from_secs(2))??;
        let child = preview.insert(start_preview()?);
        wait_for("6 active, 10 queued")?;
        kill_process(Pid::from_child(child), Signal::USR1)?;
        wait_for("1 cancelled")?;
        Ok(listing)
    })();
    *access.block.lock() = false;
    access.resume.notify_all();
    let exit = preview.map(|mut child| child.wait()).transpose()?;
    for reader in readers {
        assert_eq!(reader.join().unwrap()?, 1);
    }
    assert_eq!(result?, (13, 1));
    assert!(exit.unwrap().success());
    let transferred = 15;
    assert_eq!(access.bytes.load(Ordering::Relaxed), transferred);
    wait_for(if shared {
        "0 active, 0 queued, 0 buffered hits, 1 cancelled"
    } else {
        "0 active, 0 queued, 1 cancelled"
    })?;
    // Interrupt during metadata lookup. The worker is still busy but
    // should skip the actual transfer once that lookup returns.
    *access.block.lock() = true;
    let mut active = start_preview()?;
    let result = (|| -> Result<()> {
        wait_for("1 active, 0 queued")?;
        kill_process(Pid::from_child(&active), Signal::USR1)?;
        wait_for("2 cancelled")
    })();
    *access.block.lock() = false;
    access.resume.notify_all();
    let exit = active.wait()?;
    result?;
    assert!(exit.success());
    wait_for(if shared {
        "0 active, 0 queued, 0 buffered hits, 2 cancelled"
    } else {
        "0 active, 0 queued, 2 cancelled"
    })?;
    assert_eq!(access.bytes.load(Ordering::Relaxed), transferred);
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn pending_names_survive_shortcut_discovery_and_prevent_projection() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    // Simulate a previous write-back session with unsynced folders.
    drop(mount(home, &access, Duration::ZERO)?);
    let db = rusqlite::Connection::open(home.join("state/index.sqlite"))?;
    db.execute_batch(
        "INSERT INTO pending_dirs VALUES('/.Shared-Dest','/',0,'pending');
         INSERT INTO pending_dirs VALUES('/Projects','/',0,'pending');",
    )?;
    let session = fuser::Session::new(
        mount(home, &access, Duration::from_secs(15))?,
        &m,
        &fuser::Config::default(),
    )?
    .spawn()?;
    assert!(m.join(".Shared-Dest").is_dir());
    assert!(m.join("Projects").symlink_metadata()?.is_dir());
    assert!(!m.join("Work/Reports").try_exists()?);
    assert!(!m.join(".shared-dest").try_exists()?);
    session.umount_and_join()?;
    assert_eq!(
        db.query_row("SELECT count(*) FROM pending_dirs", [], |r| r
            .get::<_, i64>(0))?,
        2
    );
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shortcuts_deduplicate_follow_moves_and_protect_owner_and_direct_paths() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    let p = m.join("Projects");
    let r = m.join("Work/Reports");
    let run = || -> Result<_> {
        let fs = mount(home, &access, Duration::ZERO)?;
        Ok(fuser::Session::new(fs, &m, &fuser::Config::default())?.spawn()?)
    };
    let session = run()?;
    let target = fs::read_link(&p)?;
    assert!(target.starts_with(".shared-dest"));
    assert_eq!(target.components().count(), 2);
    assert_eq!(fs::read_link(&r)?, Path::new("..").join(&target));
    assert_eq!(fs::read_dir(m.join(".shared-dest"))?.count(), 1);
    assert!(fs::read_dir(&m)?.any(|e| {
        e.is_ok_and(|e| e.file_name() == "Projects" && e.file_type().unwrap().is_symlink())
    }));
    let f = File::open(p.join("nested/notes"))?;
    let mut chunk = [0; 5];
    f.read_exact_at(&mut chunk, 8)?;
    assert_eq!(&chunk, b"bytes");
    assert_eq!(access.bytes.load(Ordering::Relaxed), 5);
    for dir in [&p, &r, &m.join(&target)] {
        assert_eq!(fs::read(dir.join("nested/notes"))?, b"owner's bytes");
        assert!(fs::write(dir.join("nested/notes"), "bad").is_err());
        assert!(fs::create_dir(dir.join("new")).is_err());
        assert!(fs::remove_file(dir.join("nested/notes")).is_err());
        assert!(fs::rename(dir, m.join("moved")).is_err());
    }
    assert!(symlink("/etc", m.join("arbitrary")).is_err());
    assert!(fs::remove_file(&p).is_err());
    assert!(fs::remove_dir(m.join("Projects/")).is_err());
    assert!(fs::remove_dir_all(m.join("Work")).is_err());
    assert!(fs::remove_dir_all(m.join(".shared-dest")).is_err());
    access.revoked.store(true, Ordering::Release);
    assert_eq!(
        f.read_at(&mut chunk, 0).unwrap_err().raw_os_error(),
        Some(libc::EACCES)
    );
    assert!(
        fs::read_dir(&p)
            .and_then(|mut d| d.next().unwrap())
            .is_err()
    );
    drop(f);
    access.revoked.store(false, Ordering::Release);
    session.umount_and_join()?;
    assert!(!home.join("mine/.shared-dest").exists());
    assert_eq!(
        fs::read(home.join("owner/a/nested/notes"))?,
        b"owner's bytes"
    );
    let db = rusqlite::Connection::open(home.join("state/index.sqlite"))?;
    for table in ["files", "ranges"] {
        assert_eq!(
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                .get::<_, i64>(0))?,
            0
        );
    }
    let session = run()?;
    assert_eq!(fs::read_link(&p)?, target);
    access.aliases.lock().unwrap().clear();
    access.add("/Work/Changed", "ref1", "a");
    assert!(fs::read_link(&p).is_err());
    assert_eq!(
        fs::read_link(m.join("Work/Changed"))?,
        Path::new("..").join(&target)
    );
    access.add("/Work/Changed", "ref1", "b");
    assert_ne!(
        fs::read_link(m.join("Work/Changed"))?,
        Path::new("..").join(&target)
    );
    assert!(!m.join(&target).try_exists()?);
    assert_eq!(fs::read(m.join("Work/Changed/notes"))?, b"replacement");
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn shared_shortcut_takes_precedence_over_virtual_search_marker() -> Result<()> {
    let (tmp, access) = fixture()?;
    access.add("/.trackerignore", "ref3", "a");
    let m = tmp.path().join("mnt");
    let session = fuser::Session::new(
        mount(tmp.path(), &access, Duration::ZERO)?.with_tracker_ignore(true),
        &m,
        &fuser::Config::default(),
    )?
    .spawn()?;
    assert!(fs::read_dir(&m)?.any(|e| e.unwrap().file_name() == ".trackerignore"));
    assert_eq!(
        fs::read_link(m.join(".trackerignore"))?,
        fs::read_link(m.join("Projects"))?
    );
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn real_entries_win_and_late_collision_cannot_redirect_old_links() -> Result<()> {
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    let session = fuser::Session::new(
        mount(home, &access, Duration::ZERO)?,
        &m,
        &fuser::Config::default(),
    )?
    .spawn()?;
    let link = fs::read_link(m.join("Projects"))?;
    let old = File::open(m.join(&link).join("nested/notes"))?;
    fs::create_dir_all(home.join("mine").join(&link).join("nested"))?;
    fs::write(home.join("mine").join(&link).join("nested/notes"), "wrong")?;
    fs::write(home.join("mine/.shared-dest/real"), "visible")?;
    assert_eq!(fs::read(m.join(".shared-dest/real"))?, b"visible");
    assert!(fs::read(m.join(&link).join("nested/notes")).is_err());
    assert!(old.read_at(&mut [0], 0).is_err());
    assert!(fs::read_link(m.join("Projects")).is_err());
    drop(old);
    session.umount_and_join()?;
    fs::rename(
        home.join("mine/.shared-dest"),
        home.join("mine/.SHARED-DEST"),
    )?;
    let session = fuser::Session::new(
        mount(home, &access, Duration::from_secs(15))?,
        &m,
        &fuser::Config::default(),
    )?
    .spawn()?;
    assert!(fs::read_link(m.join("Projects")).is_err());
    assert!(fs::read_link(m.join("Work/Reports")).is_err());
    assert_eq!(fs::read(m.join(".SHARED-DEST/real"))?, b"visible");
    session.umount_and_join()?;
    Ok(())
}
