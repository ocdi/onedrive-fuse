//! Two independent drives; only the shared read APIs can touch the owner.
use anyhow::{Result, bail};
use onedrive_fuse::{
    activity,
    cache::Cache,
    drive::{
        Change, DeltaPage, Drive, Item, Listing, Local, Replacement, Shortcut, Shortcuts, Version,
        error, split,
    },
    fs::Mount,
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
    revoked: AtomicBool,
    bytes: AtomicUsize,
    aliases: Mutex<BTreeMap<String, Shortcut>>,
    listings: Mutex<BTreeMap<String, usize>>,
    changes: Mutex<Vec<Change>>,
    hold_listings: parking_lot::Mutex<bool>,
    held_root: AtomicBool,
    block: parking_lot::Mutex<bool>,
    resume: parking_lot::Condvar,
}

impl Access {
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
    fn shared_children(&self, link: &Shortcut, path: &str, _folder_id: &str) -> Result<Listing> {
        assert_eq!(link.drive, "other");
        self.owner.list(&format!("/{}{path}", link.folder))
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
    fn download(&self, _: &str, _: &Version, _: &mut File) -> Result<()> {
        panic!("unexpected download")
    }
    fn read_range(&self, path: &str, item: &Item, offset: u64, dest: &mut [u8]) -> Result<()> {
        self.mine.read_range(path, item, offset, dest)
    }
    fn upload(&self, _: &str, _: Option<&Version>, _: &Path) -> Result<Item> {
        panic!("unexpected upload")
    }
    fn mkdir(&self, _: &str) -> Result<()> {
        panic!("unexpected mkdir")
    }
    fn rename(&self, _: &str, _: &str, _: &Version, _: Option<Replacement<'_>>) -> Result<Item> {
        panic!("unexpected rename")
    }
    fn remove_file(&self, _: &str, _: &Version) -> Result<()> {
        panic!("unexpected deletion")
    }
}

fn mount(home: &Path, access: &Arc<Access>, ttl: Duration) -> Result<Mount> {
    let drive = Drives {
        mine: Local(home.join("mine")),
        owner: Local(home.join("owner")),
        access: access.clone(),
    };
    Mount::new(
        Box::new(drive),
        Cache::open(&home.join("state"), 1 << 20)?,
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

#[test]
fn cannot_enable_on_a_writable_mount() -> Result<()> {
    let (tmp, _) = fixture()?;
    let cache = Cache::open(&tmp.path().join("state"), 1000)?;
    let fs = Mount::new(
        Box::new(Local(tmp.path().join("mine"))),
        cache,
        true,
        Duration::ZERO,
    )?;
    assert!(fs.with_shared_folders(true).is_err());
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
fn sequential_shared_reads_are_buffered_only_on_the_same_open_handle() -> Result<()> {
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
    assert_eq!(fetched(), 65536 + 262144 + 65536);
    assert_eq!(first.read_at(&mut buf, 399_995)?, 5);
    assert_eq!(&buf[..5], &data[399_995..]);
    assert_eq!(first.read_at(&mut buf, 400_000)?, 0);
    assert_eq!(fetched(), 65536 + 262144 + 65536 + 5);
    let third = File::open(&path)?;
    third.read_exact_at(&mut buf, 0)?;
    access.revoked.store(true, Ordering::Release);
    // A rewind into an already consumed range must check access again.
    assert_eq!(
        second.read_at(&mut buf, 69632).unwrap_err().raw_os_error(),
        Some(libc::EACCES)
    );
    // The refusal through one handle also invalidates the others' buffers.
    assert_eq!(
        third.read_at(&mut buf, 4096).unwrap_err().raw_os_error(),
        Some(libc::EACCES)
    );
    drop((first, second, third));
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse, fusermount3 and python3"]
fn shared_preview_burst_does_not_block_browsing_or_download_cancelled_reads() -> Result<()> {
    use rustix::process::{Pid, Signal, kill_process};
    let (tmp, access) = fixture()?;
    let home = tmp.path();
    let m = home.join("mnt");
    let state = home.join("state");
    let mount = mount(home, &access, Duration::ZERO)?;
    let _stats = activity::Server::start(&state, &mount)?;
    let mut config = fuser::Config::default();
    config.n_threads = Some(2);
    let session = fuser::Session::new(mount, &m, &config)?.spawn()?;
    let path = m.join("Projects/nested/notes");
    *access.block.lock() = true;
    let readers: Vec<_> = (0..15)
        .map(|_| {
            let path = path.clone();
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
            .arg(&path)
            .spawn()
    };
    let mut preview = None;
    let result = (|| -> Result<_> {
        wait_for("Shared reads: 6 active, 9 queued")?;
        // Keep every range worker blocked until both directory requests finish.
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let browse = || -> std::io::Result<_> {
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
        wait_for("6 active, 9 queued, 0 buffered hits, 1 cancelled")?;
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
    assert_eq!(access.bytes.load(Ordering::Relaxed), 15);
    wait_for("0 active, 0 queued, 0 buffered hits, 1 cancelled")?;
    // Interrupt during metadata lookup. The worker is still busy but
    // should skip the actual transfer once that lookup returns.
    *access.block.lock() = true;
    let mut active = start_preview()?;
    let result = (|| -> Result<()> {
        wait_for("1 active, 0 queued")?;
        kill_process(Pid::from_child(&active), Signal::USR1)?;
        wait_for("1 active, 0 queued, 0 buffered hits, 2 cancelled")
    })();
    *access.block.lock() = false;
    access.resume.notify_all();
    let exit = active.wait()?;
    result?;
    assert!(exit.success());
    wait_for("0 active, 0 queued, 0 buffered hits, 2 cancelled")?;
    assert_eq!(access.bytes.load(Ordering::Relaxed), 15);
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
