//! Exercise a folder-scoped backend with the same relative-path contract
//! as Graph, including the one-time conversion from old profile databases.
use anyhow::{Result, ensure};
use onedrive_fuse::{
    cache::{Cache, Window},
    drive::{DeltaPage, Drive, Folder, Item, Listing, Local, Replacement, Version},
    fs::Mount,
    local_only::Rules,
};
use rusqlite::Connection;
use std::{
    fs::{self, File},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const VIEW: &str = "/Projects/α%_";
const SIBLING: &str = "/Projects/α%_2";
const LIMIT: u64 = 1024 * 1024;

#[test]
fn verify_rejects_same_folder_id_under_a_renamed_ancestor() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let remote = tmp.path().join("remote");
    fs::create_dir_all(remote.join(&VIEW[1..]))?;
    let cache = Cache::open(&state, LIMIT)?;
    cache.bind(&View::new(&remote, VIEW))?;
    let check = || {
        Cache::verify(&state, "/", false, |_| {
            Ok(Box::new(View::new(&remote, VIEW)))
        })
    };
    assert!(!check()?.attention);
    let db = Connection::open(state.join("index.sqlite"))?;
    db.execute("INSERT INTO pins VALUES('/Projects',0)", [])?;
    let report = check()?;
    assert!(
        report.attention
            && report
                .text
                .contains("Incomplete inherited pin (drive path)\t\"/Projects\"")
    );
    db.execute("UPDATE mount_scope SET path='/Before/α%_'", [])?;
    assert!(
        check()
            .err()
            .unwrap()
            .to_string()
            .contains("moved or renamed")
    );
    Ok(())
}

struct View {
    local: Local,
    path: &'static str,
    gate: Option<(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>)>,
    rename_gate: Option<RenameGate>,
    delta_gate: Option<(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>)>,
    watch_file: Option<&'static str>,
    discovery: Option<mpsc::Sender<()>>,
    offline: bool,
    locked: Option<Arc<AtomicBool>>,
}

struct RenameGate {
    moved: mpsc::Sender<()>,
    old_path_read: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl View {
    fn new(root: &Path, path: &'static str) -> Self {
        Self {
            local: Local(root.join(&path[1..])),
            path,
            gate: None,
            rename_gate: None,
            delta_gate: None,
            watch_file: None,
            discovery: None,
            offline: false,
            locked: None,
        }
    }
}

impl Drive for View {
    fn offline(&self) -> bool {
        self.offline
    }
    fn notification_url(&self) -> Result<Option<String>> {
        if let Some(tx) = &self.discovery {
            tx.send(())?;
        }
        Ok(None)
    }
    fn identity(&self) -> String {
        match self.path {
            VIEW => "test/items/b",
            SIBLING => "test/items/c",
            "/" => "test/root",
            _ => unreachable!(),
        }
        .into()
    }
    fn drive_identity(&self) -> String {
        "test/root".into()
    }
    fn delta_root(&self) -> Result<Option<String>> {
        Ok((self.delta_gate.is_some() || self.watch_file.is_some()).then(|| "root".into()))
    }
    fn delta_page(&self, link: Option<&str>) -> Result<DeltaPage> {
        if let Some(name) = self.watch_file {
            let item = self.list("/")?.remove(name).unwrap();
            let version = item.version.as_ref().unwrap();
            let cursor = format!("{}:{}", version.id, version.etag);
            let changes = if link.is_some_and(|previous| previous != cursor) {
                vec![onedrive_fuse::drive::Change {
                    id: version.id.clone(),
                    parent: Some("root".into()),
                    name: Some(name.into()),
                    deleted: false,
                    file: Some(item),
                }]
            } else {
                Vec::new()
            };
            return Ok(DeltaPage {
                changes,
                link: cursor,
                more: false,
            });
        }
        let (started, resume) = self.delta_gate.as_ref().unwrap();
        started.send(())?;
        if link.is_some() || self.discovery.is_some() {
            resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))?;
        }
        Ok(DeltaPage {
            changes: vec![],
            link: "cursor".into(),
            more: false,
        })
    }
    fn web_url(&self) -> Option<&str> {
        match self.path {
            VIEW => Some("https://onedrive.live.com/?id=b"),
            SIBLING => Some("https://onedrive.live.com/?id=c"),
            _ => None,
        }
    }
    fn folder_chain(&self, id: &str) -> Result<Vec<Folder>> {
        ensure!(
            matches!(id, "test/items/b" | "test/items/c"),
            "Unknown binding"
        );
        let (name, id) = if id == "test/items/b" {
            ("α%_", "b")
        } else {
            ("α%_2", "c")
        };
        Ok(vec![
            Folder {
                name: "Projects".into(),
                id: "a".into(),
            },
            Folder {
                name: name.into(),
                id: id.into(),
            },
        ])
    }
    fn list(&self, path: &str) -> Result<Listing> {
        if self.gate.is_some() {
            // The stalled-create fixture pins the destination first. It
            // must finish the entire copy without refreshing any listing.
            anyhow::bail!("Unexpected remote listing during tree copy");
        }
        let mut listing = self.local.list(path)?;
        if self.path == "/" {
            for (parent, name, id) in [
                ("/", "Projects", "a"),
                ("/Projects", "α%_", "b"),
                ("/Projects", "α%_2", "c"),
            ] {
                if path == parent
                    && let Some(item) = listing.get_mut(name)
                {
                    item.version.as_mut().unwrap().id = id.into();
                }
            }
        }
        Ok(listing)
    }
    fn download(&self, path: &str, v: &Version, file: &mut File) -> Result<()> {
        self.local.download(path, v, file)
    }
    fn read_range(&self, path: &str, item: &Item, offset: u64, buf: &mut [u8]) -> Result<()> {
        let result = self.local.read_range(path, item, offset, buf);
        if let Some(gate) = &self.rename_gate
            && path == "/notes"
            && result.is_err()
        {
            gate.old_path_read.send(())?;
        }
        result
    }
    fn upload(&self, path: &str, v: Option<&Version>, file: &Path) -> Result<Item> {
        if let Some(locked) = &self.locked {
            let busy = onedrive_fuse::drive::error(libc::EBUSY);
            if path == "/busy" {
                return Err(busy);
            }
            if path.ends_with(".xlsx") && locked.load(Ordering::Acquire) {
                return Err(busy.context(onedrive_fuse::drive::UploadLocked(Duration::ZERO)));
            }
        }
        self.local.upload(path, v, file)
    }
    fn mkdir(&self, path: &str) -> Result<()> {
        if path == "/parent"
            && let Some((started, release)) = &self.gate
        {
            started.send(())?;
            release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(15))?;
        }
        self.local.mkdir(path)
    }
    fn existing_folder(&self, path: &str) -> Result<Item> {
        self.local.existing_folder(path)
    }
    fn rename(
        &self,
        from: &str,
        to: &str,
        v: &Version,
        replace: Option<Replacement<'_>>,
    ) -> Result<Item> {
        let item = self.local.rename(from, to, v, replace)?;
        if let Some(gate) = &self.rename_gate {
            gate.moved.send(())?;
            gate.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(6))?;
        }
        Ok(item)
    }
    fn remove_file(&self, path: &str, v: &Version) -> Result<()> {
        self.local.remove_file(path, v)
    }
    fn remove_dir(&self, path: &str, v: &Version) -> Result<()> {
        self.local.remove_dir(path, v)
    }
}

#[test]
#[ignore = "requires FUSE and keepassxc-cli"]
fn keepassxc_two_mounts_refresh_before_reopen() -> Result<()> {
    const NAME: &str = "fixture.kdbx";
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let remote = home.join("remote");
    fs::create_dir(&remote)?;
    let key = home.join("fixture.key");
    fs::write(&key, [42; 32])?;
    let run = |dir: &Path, action: &str, args: &[&str]| -> Result<String> {
        let mut cmd = std::process::Command::new("keepassxc-cli");
        cmd.env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .arg(action);
        if action == "db-create" {
            cmd.arg("--set-key-file");
        } else {
            cmd.args(["--no-password", "-k"]);
        }
        let output = cmd.arg(&key).arg(dir.join(NAME)).args(args).output()?;
        ensure!(
            output.status.success(),
            "KeePassXC {action} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    };
    run(&remote, "db-create", &[])?;
    let start = |name: &str| -> Result<_> {
        let m = home.join(name);
        fs::create_dir(&m)?;
        let state = home.join(format!("{name}-state"));
        let mut drive = View::new(&remote, "/");
        drive.watch_file = Some(NAME);
        let mount = Mount::new(
            Box::new(drive),
            Cache::open(&state, LIMIT)?,
            true,
            Duration::from_secs(60),
        )?
        .with_delta_options(Duration::from_secs(1), true)?
        .with_write_back()?;
        let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
        let db = Connection::open(state.join("index.sqlite"))?;
        run(&m, "ls", &[])?;
        Ok((m, session, db))
    };
    let (a, first, db_a) = start("a")?;
    let (b, second, db_b) = start("b")?;
    for (writer, reader, db, entry) in [(&a, &b, &db_b, "first"), (&b, &a, &db_a, "second")] {
        let revision = || -> Result<_> {
            Ok(Local(remote.clone()).list("/")?[NAME]
                .version
                .clone()
                .unwrap())
        };
        let before = revision()?;
        run(writer, "add", &[entry])?;
        let start = Instant::now();
        loop {
            let current = revision()?;
            if current != before && db.prepare("SELECT 1 FROM files WHERE path='/fixture.kdbx' AND state='clean' AND id=? AND etag=?")?
                .exists([&current.id, &current.etag])? {
                break;
            }
            ensure!(
                start.elapsed() < Duration::from_secs(12),
                "No automatic refresh after {entry} save, remote changed={}",
                current != before
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!db.prepare("SELECT 1 FROM pins")?.exists([])?);
        let entries = run(reader, "ls", &[])?;
        assert!(entries.contains("first") && entries.contains(entry));
    }
    first.umount_and_join()?;
    second.umount_and_join()?;
    Ok(())
}

#[test]
fn discovery_follows_delta_and_respects_mount_options() -> Result<()> {
    for (ttl, interval, offline, polling_only) in [
        (15, 30, false, false),
        (15, 30, false, true),
        (15, 30, true, false),
        (0, 30, false, false),
        (15, 0, false, false),
    ] {
        let tmp = tempfile::tempdir()?;
        let mut drive = View::new(tmp.path(), "/");
        let (started, delta) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let (found, discovery) = mpsc::channel();
        drive.delta_gate = Some((started, Mutex::new(resume)));
        drive.discovery = Some(found);
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        if offline {
            cache.bind(&drive)?;
        }
        drive.offline = offline;
        let mount = Mount::new(Box::new(drive), cache, false, Duration::from_secs(ttl))?
            .with_delta_options(Duration::from_secs(interval), polling_only)?;
        if ttl > 0 && interval > 0 && !offline {
            delta.recv_timeout(Duration::from_secs(2))?;
            assert!(discovery.try_recv().is_err());
            release.send(())?;
            if !polling_only {
                discovery.recv_timeout(Duration::from_secs(2))?;
            }
        }
        drop(mount);
        assert!(delta.try_recv().is_err());
        assert!(discovery.try_recv().is_err());
    }
    Ok(())
}

fn blobs(state: &Path) -> Result<Vec<String>> {
    let db = Connection::open(state.join("index.sqlite"))?;
    Ok(db
        .prepare("SELECT blob FROM files UNION ALL SELECT blob FROM ranges ORDER BY blob")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

#[test]
fn legacy_keys_upgrade_once_without_touching_contents_or_the_delta_cursor() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let remote = tmp.path().join("remote");
    let view = View::new(&remote, VIEW);
    let full = View::new(&remote, "/");
    fs::create_dir_all(view.local.0.join(&VIEW[1..]))?;
    fs::write(view.local.0.join("notes"), "cached")?;
    fs::write(view.local.0.join("partial"), "range")?;
    let contents = view.list("/")?;
    let item = &contents["partial"];
    let mut buf = [0; 5];
    {
        let cache = Cache::open(&state, LIMIT)?;
        cache.pin(&view.local, "/notes")?;
        cache.read_range(
            &view.local,
            "/partial",
            item,
            &mut Window::default(),
            0,
            &mut buf,
        )?;
    }
    // The old binding carried only the folder's Graph URL. All entries,
    // including the mounted root, were relative to that folder.
    let db = Connection::open(state.join("index.sqlite"))?;
    db.execute_batch("DELETE FROM mount_scope;
        UPDATE drive SET identity='test/items/b';
        INSERT INTO delta VALUES(1,'cursor',1);
        INSERT INTO local_dirs VALUES('/target','tree');
        INSERT INTO pins VALUES('/',1);
        INSERT INTO directories SELECT '/Projects/α%_',checked,listing FROM directories WHERE path='/';")?;
    let before = blobs(&state)?;
    assert_eq!(before.len(), 2);
    // A failed migration rolls back all six tables and the binding.
    db.execute_batch("CREATE TRIGGER abort_upgrade BEFORE UPDATE ON pins BEGIN SELECT RAISE(ABORT,'rollback'); END;")?;
    assert!(Cache::open(&state, LIMIT)?.bind(&full).is_err());
    assert_eq!(
        db.query_row("SELECT path FROM files", [], |r| r.get::<_, String>(0))?,
        "/notes"
    );
    db.execute_batch("DROP TRIGGER abort_upgrade")?;
    fs::rename(&remote, tmp.path().join("disconnected"))?;
    for drive in [&full, &view, &full] {
        let cache = Cache::open(&state, LIMIT)?;
        cache.bind(drive)?;
        assert!(
            cache
                .cached(&format!("{VIEW}/notes"), Some(&contents["notes"]), false)?
                .is_some()
        );
        buf.fill(0);
        cache.read_range(
            drive,
            &format!("{VIEW}/partial"),
            item,
            &mut Window::default(),
            0,
            &mut buf,
        )?;
        assert_eq!(&buf, b"range");
        assert_eq!(blobs(&state)?, before);
    }
    let value = |sql: &str| db.query_row(sql, [], |r| r.get::<_, String>(0));
    assert_eq!(value("SELECT parent FROM files")?, VIEW);
    assert_eq!(value("SELECT DISTINCT parent FROM members")?, VIEW);
    assert_eq!(
        value("SELECT path FROM local_dirs")?,
        format!("{VIEW}/target")
    );
    assert_eq!(value("SELECT min(path) FROM pins")?, VIEW);
    assert_eq!(value("SELECT link FROM delta")?, "cursor");
    assert!(Cache::open(&state, LIMIT)?.bind(&Local(remote)).is_err());
    Ok(())
}

#[test]
fn legacy_edit_stays_recoverable_in_its_original_folder() -> Result<()> {
    use std::io::Write;
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let view = View::new(tmp.path(), VIEW);
    {
        let cache = Cache::open(&state, LIMIT)?;
        let mut edit = cache.acquire(&view.local, "/draft", None, false, true)?;
        edit.write_all(b"keep this")?;
        edit.sync_all()?;
    }
    let db = Connection::open(state.join("index.sqlite"))?;
    db.execute("INSERT INTO drive VALUES(?)", [view.identity()])?;
    assert!(
        Cache::open(&state, LIMIT)?
            .bind(&View::new(tmp.path(), "/"))
            .is_err()
    );
    assert_eq!(Cache::live_status(&state)?[0].path, "/draft");
    {
        let cache = Cache::open(&state, LIMIT)?;
        cache.bind(&view)?;
        assert_eq!(cache.pending()?[0].path, format!("{VIEW}/draft"));
        assert_eq!(Cache::live_status(&state)?[0].path, "/draft");
    }
    let dest = tmp.path().join("saved");
    Cache::open(&state, LIMIT)?.rescue("/draft", &dest)?;
    assert_eq!(fs::read(dest)?, b"keep this");
    Cache::open(&state, LIMIT)?.bind(&View::new(tmp.path(), "/"))?;
    Ok(())
}

#[test]
fn browser_link_tracks_the_last_successfully_bound_folder() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    for path in [VIEW, SIBLING, "/"] {
        let view = View::new(tmp.path(), path);
        Cache::open(&state, LIMIT)?.bind(&view)?;
        assert!(
            Cache::open(&state, LIMIT)?
                .bind(&Local(tmp.path().into()))
                .is_err()
        );
        let db = Connection::open(state.join("index.sqlite"))?;
        let link: Option<String> = db.query_row(
            "SELECT url FROM mount_scope LEFT JOIN mount_web USING(singleton,identity)",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(link.as_deref(), view.web_url());
    }
    Ok(())
}

#[test]
fn refused_profile_save_keeps_offline_root_listing() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let open = || Cache::open(&state, LIMIT);
    let root = View::new(tmp.path(), "/");
    fs::create_dir(tmp.path().join("Projects"))?;
    let cache = open()?;
    cache.bind(&root)?;
    let mut listing = root.list("/")?;
    listing
        .get_mut("Projects")
        .unwrap()
        .version
        .as_mut()
        .unwrap()
        .id = "previous".into();
    drop(cache);
    let db = Connection::open(state.join("index.sqlite"))?;
    db.execute(
        "INSERT INTO directories VALUES('/',1,?)",
        [serde_json::to_vec(&listing)?],
    )?;
    db.execute(
        "INSERT INTO members VALUES('/','Projects','previous',1)",
        [],
    )?;
    let checked = || {
        db.query_row("SELECT checked FROM directories WHERE path='/'", [], |r| {
            r.get::<_, i64>(0)
        })
    };
    let before = checked()?;
    assert_ne!(before, -2);
    let mut child = View::new(tmp.path(), VIEW);
    let err = open()?
        .bind_for_setup(&mut child, true, |_| anyhow::bail!("profile busy"))
        .unwrap_err();
    assert_eq!(err.to_string(), "profile busy");
    assert_eq!(checked()?, before);
    open()?.offline()?;
    db.execute_batch(
        "CREATE TRIGGER fail_selection BEFORE INSERT ON mount_scope
        BEGIN SELECT RAISE(ABORT,'selection failed'); END;",
    )?;
    let failure = open()?
        .bind_for_setup(&mut child, true, |_| Ok(Some(File::open(tmp.path())?)))
        .unwrap_err();
    assert!(failure.to_string().contains("Profile saved"));
    assert!(format!("{failure:#}").contains("selection failed"));
    assert!(
        open()?
            .offline()
            .err()
            .unwrap()
            .to_string()
            .contains("interrupted")
    );
    db.execute_batch("DROP TRIGGER fail_selection")?;
    let profile = tmp.path().join("profile.toml");
    open()?.with_profile_path(&profile).bind(&root)?;
    let retained = open()?.offline()?;
    let failure = open()?
        .bind_for_setup(&mut child, true, |_| Ok(Some(File::open("/dev/null")?)))
        .unwrap_err();
    assert!(failure.to_string().contains("directory sync failed"));
    assert_eq!(checked()?, before);
    assert!(open()?.offline().is_err());
    assert!(open()?.bind(&*retained).is_err());
    let rejected = open()?
        .with_profile_path(&profile)
        .bind_for_setup(&mut child, true, |_| anyhow::bail!("profile busy"))
        .unwrap_err();
    assert_eq!(rejected.to_string(), "profile busy");
    assert!(open()?.offline().is_err());
    assert!(open()?.bind(&child).is_err());
    assert!(
        open()?
            .with_profile_path(Path::new("/dev/null/profile.toml"))
            .bind_for_setup(&mut child, false, |_| Ok(None))
            .is_err()
    );
    assert!(open()?.offline().is_err());
    open()?
        .with_profile_path(&profile)
        .bind_for_setup(&mut child, false, |_| Ok(None))?;
    assert_eq!(checked()?, -2);
    Ok(())
}

#[test]
fn refused_profile_save_preserves_offline_folder_and_web_url() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let open = || Cache::open(&state, LIMIT);
    let mut first = View::new(tmp.path(), VIEW);
    let mut second = View::new(tmp.path(), SIBLING);
    open()?.bind(&first)?;
    let selection = || -> Result<(String, String)> {
        let db = Connection::open(state.join("index.sqlite"))?;
        Ok(db.query_row(
            "SELECT path,url FROM mount_scope JOIN mount_web USING(identity)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    };
    Connection::open(state.join("index.sqlite"))?.execute(
        "UPDATE mount_web SET url='https://example.invalid/previous'",
        [],
    )?;
    let before = selection()?;
    assert!(
        open()?
            .bind_for_setup(&mut first, true, |_| anyhow::bail!("profile busy"))
            .is_err()
    );
    assert_eq!(selection()?, before);
    let err = open()?
        .bind_for_setup(&mut second, true, |_| anyhow::bail!("profile busy"))
        .unwrap_err();
    assert_eq!(err.to_string(), "profile busy");
    assert_eq!(selection()?, before);
    let db = Connection::open(state.join("index.sqlite"))?;
    open()?.bind_for_setup(&mut second, false, |_| {
        assert_eq!(
            db.query_row("SELECT count(*) FROM setup_pending", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Ok(None)
    })?;
    assert_eq!(
        selection()?,
        (SIBLING.into(), second.web_url().unwrap().into())
    );
    db.execute("INSERT INTO setup_pending VALUES(1)", [])?;
    for folder in [VIEW, SIBLING] {
        db.execute("INSERT INTO pins VALUES(?,1)", [format!("{folder}/file")])?;
    }
    assert!(open()?.unpin("/file").is_err());
    assert_eq!(
        db.query_row("SELECT count(*) FROM pins", [], |r| r.get::<_, i64>(0))?,
        2
    );
    Ok(())
}

#[test]
fn sibling_mounts_keep_same_named_files_and_pins_separate() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let open = || Cache::open(&state, LIMIT);
    let first = View::new(tmp.path(), VIEW);
    let second = View::new(tmp.path(), SIBLING);
    for view in [&first, &second] {
        fs::create_dir_all(&view.local.0)?;
        fs::write(view.local.0.join("notes"), view.path)?;
        open()?.pin(view, "/notes")?;
    }
    let before = blobs(&state)?;
    assert_eq!(before.len(), 2);
    let other = format!("{SIBLING}/notes");
    let item = &second.list("/")?["notes"];
    {
        let cache = open()?;
        cache.bind(&first)?;
        assert!(cache.cached(&other, Some(item), false).is_err());
        assert!(cache.acquire(&first, &other, None, false, true).is_err());
        assert!(cache.pending()?.is_empty());
    }
    open()?.unpin("/notes")?;
    assert_eq!(open()?.clear_clean()?, 1);
    let cache = open()?;
    cache.bind(&second)?;
    let mut file = cache.cached(&other, Some(item), false)?.unwrap();
    assert_eq!(std::io::read_to_string(&mut file)?, SIBLING);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn desktop_markers_follow_the_mounted_folder_online_and_offline() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let m = tmp.path().join("mnt");
    fs::create_dir(&m)?;
    let drive = View::new(&tmp.path().join("remote"), VIEW);
    let folder = drive.local.0.clone();
    fs::create_dir_all(&folder)?;
    let state = tmp.path().join("state");
    let marker = format!(".Trash-{}", rustix::process::geteuid().as_raw());
    let check = |mount: Mount| -> Result<()> {
        let mount = mount
            .with_no_trash(true)
            .with_tracker_ignore(true)
            .with_write_back()?;
        let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
        assert!(m.join(&marker).is_file());
        assert!(m.join(".trackerignore").is_file());
        assert_eq!(fs::read_dir(&m)?.count(), 0);
        session.umount_and_join()?;
        Ok(())
    };
    let cache = Cache::open(&state, LIMIT)?;
    check(Mount::new(
        Box::new(drive),
        cache,
        true,
        Duration::from_secs(60),
    )?)?;
    let cache = Cache::open(&state, LIMIT)?;
    check(Mount::new(cache.offline()?, cache, true, Duration::MAX)?)?;
    assert!(!folder.join(marker).try_exists()?);
    assert!(!folder.join(".trackerignore").try_exists()?);
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn first_fuse_request_wakes_an_idle_delta_worker_without_waiting_for_graph() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let m = tmp.path().join("mnt");
    fs::create_dir(&m)?;
    let mut drive = View::new(&tmp.path().join("remote"), "/");
    fs::create_dir_all(&drive.local.0)?;
    let (started, polls) = mpsc::channel();
    let (resume, blocked) = mpsc::channel();
    drive.delta_gate = Some((started, Mutex::new(blocked)));
    let cache = Cache::open(&tmp.path().join("state"), LIMIT)?;
    let mount = Mount::new(Box::new(drive), cache, false, Duration::from_secs(60))?
        .with_delta(Duration::from_secs(6))?;
    polls.recv_timeout(Duration::from_secs(2))?; // Startup baseline.
    // With no activity the next check is 60s away. Let the 1s active wait expire.
    assert!(matches!(
        polls.recv_timeout(Duration::from_millis(1250)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    let start = Instant::now();
    assert_eq!(fs::read_dir(&m)?.count(), 0);
    polls.recv_timeout(Duration::from_millis(750))?;
    // More requests can finish even while the delta response is withheld.
    assert_eq!(fs::read_dir(&m)?.count(), 0);
    assert!(start.elapsed() < Duration::from_secs(1));
    resume.send(())?;
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn locked_uploads_retry_latest_saves_and_detect_online_changes() -> Result<()> {
    use std::io::Write;
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let mut drive = View::new(&tmp.path().join("remote"), VIEW);
    let locked = Arc::new(AtomicBool::new(true));
    drive.locked = Some(locked.clone());
    let dir = drive.local.0.clone();
    let m = tmp.path().join("mnt");
    fs::create_dir(&m)?;
    fs::create_dir_all(&dir)?;
    for name in ["a.xlsx", "b.xlsx"] {
        fs::write(dir.join(name), "original")?;
    }
    let cache = Cache::open(&state, LIMIT)?;
    let mount =
        Mount::new(Box::new(drive), cache, true, Duration::from_secs(60))?.with_write_back()?;
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    let mut writer = File::create(m.join("a.xlsx"))?;
    writer.write_all(b"local")?;
    writer.sync_all()?;
    fs::write(m.join("b.xlsx"), "mine")?;
    fs::write(m.join("busy"), "uncertain")?;
    let wait = |states: &[(&str, &str)]| -> Result<()> {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let files = Cache::live_status(&state)?;
            let found: Vec<_> = files
                .iter()
                .map(|e| (e.path.as_str(), e.state.as_str()))
                .collect();
            if found == states {
                return Ok(());
            }
            ensure!(Instant::now() < until, "Unexpected status: {found:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    wait(&[
        ("/a.xlsx", "locked"),
        ("/b.xlsx", "locked"),
        ("/busy", "pending"),
    ])?;
    writer.write_all(b" update")?;
    writer.sync_all()?;
    drop(writer);
    fs::write(m.join("b.xlsx"), "my newer edit")?;
    fs::write(m.join("save.tmp"), "saved by rename")?;
    fs::rename(m.join("save.tmp"), m.join("b.xlsx"))?;
    assert_eq!(Cache::live_status(&state)?[1].state, "locked");
    assert_eq!(fs::read(m.join("a.xlsx"))?, b"local update");
    assert_eq!(fs::read(dir.join("a.xlsx"))?, b"original");
    fs::write(dir.join("b.xlsx"), "theirs")?;
    locked.store(false, Ordering::Release);
    wait(&[("/b.xlsx", "conflict"), ("/busy", "pending")])?;
    assert_eq!(fs::read(dir.join("a.xlsx"))?, b"local update");
    assert_eq!(fs::read(dir.join("b.xlsx"))?, b"theirs");
    assert_eq!(fs::read(m.join("b.xlsx"))?, b"saved by rename");
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn locked_edits_resume_after_remount_without_retrying_ambiguous_failures() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let remote = tmp.path().join("remote");
    let mut drive = View::new(&remote, VIEW);
    drive.locked = Some(Arc::new(AtomicBool::new(true)));
    let dir = drive.local.0.clone();
    let m = tmp.path().join("mnt");
    fs::create_dir(&m)?;
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("a.xlsx"), "original")?;
    let start = |drive| -> Result<_> {
        let cache = Cache::open(&state, LIMIT)?;
        let mount =
            Mount::new(Box::new(drive), cache, true, Duration::from_secs(60))?.with_write_back()?;
        Ok(fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?)
    };
    let session = start(drive)?;
    fs::write(m.join("a.xlsx"), "mine")?;
    fs::write(m.join("busy"), "uncertain")?;
    session.umount_and_join()?;
    let entries = Cache::live_status(&state)?;
    assert_eq!(entries[0].state, "locked");
    assert_eq!(entries[1].state, "pending");
    assert_eq!(fs::read(dir.join("a.xlsx"))?, b"original");
    let session = start(View::new(&remote, VIEW))?;
    assert_eq!(fs::read(m.join("a.xlsx"))?, b"mine");
    session.umount_and_join()?;
    assert_eq!(fs::read(dir.join("a.xlsx"))?, b"mine");
    assert!(!dir.join("busy").exists());
    assert_eq!(Cache::live_status(&state)?[0].state, "pending");
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn empty_pending_folder_blocks_scope_changes_and_resumes_on_remount() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let remote = tmp.path().join("remote");
    let m = tmp.path().join("mnt");
    fs::create_dir(&m)?;
    let folder = remote.join(&VIEW[1..]);
    fs::create_dir_all(&folder)?;
    let open = || Cache::open(&state, LIMIT);
    let drive = || View::new(&remote, VIEW);
    open()?.pin(&drive(), "/")?;
    let cache = open()?;
    let mount = Mount::new(cache.offline()?, cache, true, Duration::MAX)?.with_write_back()?;
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    fs::create_dir(m.join("empty"))?;
    session.umount_and_join()?;
    assert!(!folder.join("empty").exists());
    assert!(open()?.bind(&View::new(&remote, "/")).is_err());
    let report = Cache::live_report(&state)?;
    assert!(report.files.is_empty());
    assert_eq!(report.folders, [("/empty".into(), "queued".into())]);

    let mount =
        Mount::new(Box::new(drive()), open()?, true, Duration::from_secs(60))?.with_write_back()?;
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    assert!(m.join("empty").is_dir());
    session.umount_and_join()?;
    assert!(folder.join("empty").is_dir());
    assert!(!remote.join("empty").exists());
    open()?.bind(&View::new(&remote, "/"))?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn uncached_read_during_server_move_follows_the_confirmed_version() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut drive = View::new(&tmp.path().join("remote"), VIEW);
    let dir = drive.local.0.clone();
    fs::create_dir_all(dir.join("new"))?;
    fs::write(dir.join("notes"), "original")?;
    let m = tmp.path().join("mnt");
    fs::create_dir(&m)?;
    let cache = Cache::open(&tmp.path().join("state"), LIMIT)?;
    let (moved, request) = mpsc::channel();
    let (old_path_read, missed) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    drive.rename_gate = Some(RenameGate {
        moved,
        old_path_read,
        release: Mutex::new(wait),
    });
    let mount =
        Mount::new(Box::new(drive), cache, true, Duration::from_secs(60))?.with_write_back()?;
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    fs::rename(m.join("notes"), m.join("new/notes"))?;
    request.recv_timeout(Duration::from_secs(5))?;
    // Remote rename applied, but its response (including the new eTag)
    // has not yet reached the worker. Force a read through the old path.
    let read = std::thread::spawn(move || fs::read(m.join("new/notes")));
    missed.recv_timeout(Duration::from_secs(3))?;
    release.send(())?;
    assert_eq!(read.join().unwrap()?, b"original");
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn moves_finish_locally_while_folder_creation_is_blocked() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let m = tmp.path().join("mnt");
    let mut drive = View::new(&tmp.path().join("remote"), VIEW);
    let dir = drive.local.0.clone();
    fs::create_dir(&m)?;
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("notes"), "move me")?;
    fs::write(dir.join("other"), "read me")?;
    for i in 0..19 {
        fs::write(dir.join(format!("file{i}")), "another")?;
    }
    let cache = Cache::open(&tmp.path().join("state"), LIMIT)?;
    cache.pin(&drive, "/")?;
    let (started, request) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    drive.gate = Some((started, Mutex::new(wait)));
    let mount =
        Mount::new(Box::new(drive), cache, true, Duration::from_secs(3600))?.with_write_back()?;
    let mut config = fuser::Config::default();
    config.n_threads = Some(4);
    let session = fuser::Session::new(mount, &m, &config)?.spawn()?;
    let other = File::open(m.join("other"))?;
    fs::create_dir(m.join("parent"))?;
    request.recv_timeout(Duration::from_secs(8))?;
    // A new local save still needs no remote parent, even during creation.
    fs::write(m.join("parent/tmp"), "local")?;
    fs::rename(m.join("parent/tmp"), m.join("parent/draft"))?;

    let (tx, result) = mpsc::channel();
    let src = m.join("notes");
    let dst = m.join("parent/notes");
    let mover = std::thread::spawn(move || tx.send(fs::rename(src, dst)));
    result.recv_timeout(Duration::from_secs(3))??;
    mover.join().unwrap()?;
    for i in 0..19 {
        fs::rename(
            m.join(format!("file{i}")),
            m.join(format!("parent/file{i}")),
        )?;
    }
    assert_eq!(fs::read_dir(m.join("parent"))?.count(), 21);
    assert_eq!(fs::read(m.join("parent/notes"))?, b"move me");
    assert!(!m.join("notes").exists());
    assert!(fs::write(m.join("notes"), "reused").is_err());
    assert!(fs::write(m.join("parent/notes"), "edit").is_err());
    assert!(fs::remove_file(m.join("parent/notes")).is_err());
    let jobs = Cache::live_report(&tmp.path().join("state"))?.moves;
    assert_eq!(jobs.len(), 20);
    assert!(
        jobs.iter()
            .any(|j| j.source == "/notes" && j.path == "/parent/notes")
    );
    assert_eq!(std::io::read_to_string(other)?, "read me");
    assert!(!dir.join("parent").exists());
    release.send(())?;
    session.umount_and_join()?;
    assert_eq!(fs::read_dir(dir.join("parent"))?.count(), 21);
    assert_eq!(fs::read(dir.join("parent/notes"))?, b"move me");
    assert_eq!(fs::read(dir.join("parent/draft"))?, b"local");
    assert!(!dir.join("notes").exists());
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn nested_copy_can_finish_while_folder_creation_is_blocked() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let remote = tmp.path().join("remote");
    let mut drive = View::new(&remote, VIEW);
    let parent = drive.local.0.join("parent");
    let m = tmp.path().join("mnt");
    fs::create_dir(&m)?;
    fs::create_dir_all(&drive.local.0)?;
    let (started, request) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let cache = Cache::open(&state, LIMIT)?;
    cache.pin(&drive, "/")?;
    drive.gate = Some((started, Mutex::new(wait)));
    let mount =
        Mount::new(Box::new(drive), cache, true, Duration::from_secs(3600))?.with_write_back()?;
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    fs::create_dir(m.join("parent"))?;
    request.recv_timeout(Duration::from_secs(8))?;
    // The parent POST is still waiting. Any request to list or write
    // remote children would fail: the remote directory doesn't exist.
    fs::create_dir_all(m.join("parent/nested/empty"))?;
    fs::create_dir(m.join("parent/cancel"))?;
    fs::remove_dir(m.join("parent/cancel"))?;
    for i in 0..20 {
        fs::write(
            m.join(format!("parent/nested/file{i}")),
            format!("data {i}"),
        )?;
    }
    assert_eq!(fs::read_dir(m.join("parent/nested"))?.count(), 21);
    assert_eq!(fs::read(m.join("parent/nested/file5"))?, b"data 5");
    assert!(fs::remove_dir(m.join("parent/nested")).is_err());
    assert!(fs::rename(m.join("parent"), m.join("other")).is_err());
    let report = Cache::live_report(&state)?;
    assert_eq!(report.folders.len(), 3);
    assert_eq!(report.folders[0], ("/parent".into(), "creating".into()));
    assert_eq!(report.files.len(), 20);
    assert!(report.files.iter().all(|e| e.state == "queued"));
    fs::create_dir_all(m.join("sibling/empty"))?;
    assert!(!parent.exists());
    release.send(())?;
    session.umount_and_join()?;
    assert!(parent.join("nested/empty").is_dir());
    assert!(parent.with_file_name("sibling").join("empty").is_dir());
    assert!(!parent.join("cancel").exists());
    for i in 0..20 {
        assert_eq!(
            fs::read_to_string(parent.join(format!("nested/file{i}")))?,
            format!("data {i}")
        );
    }
    let cache = Cache::open(&state, LIMIT)?;
    assert!(cache.pending()?.is_empty() && cache.pending_folders()?.is_empty());
    // Parallel siblings must all be in the on-disk directory snapshot.
    let mount = Mount::new(cache.offline()?, cache, false, Duration::MAX)?;
    let session = fuser::Session::new(mount, &m, &fuser::Config::default())?.spawn()?;
    assert_eq!(fs::read_dir(m.join("parent/nested"))?.count(), 21);
    assert_eq!(fs::read(m.join("parent/nested/file5"))?, b"data 5");
    session.umount_and_join()?;
    Ok(())
}

#[test]
#[ignore = "requires /dev/fuse and fusermount3"]
fn subfolder_to_root_and_back_reuses_data_and_keeps_writes_inside_the_view() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let remote = tmp.path().join("remote");
    let folder = remote.join(&VIEW[1..]);
    let m = tmp.path().join("mnt");
    fs::create_dir_all(&folder)?;
    fs::create_dir(&m)?;
    fs::write(remote.join("notes"), "outside")?;
    fs::write(folder.join("notes"), "inside")?;
    fs::write(folder.join("partial"), "range")?;
    let open = || Cache::open(&state, LIMIT);
    open()?.pin(&View::new(&remote, VIEW), "/notes")?;
    let mount = |path, offline: bool| -> Result<_> {
        let cache = open()?;
        let drive = if offline {
            cache.offline()?
        } else {
            Box::new(View::new(&remote, path))
        };
        let ttl = if offline {
            Duration::MAX
        } else {
            Duration::from_secs(3600)
        };
        let fs = Mount::new(drive, cache, true, ttl)?
            .with_rules(Rules::new(vec!["target".into()], None)?)
            .with_write_back()?;
        Ok(fuser::Session::new(fs, &m, &fuser::Config::default())?.spawn()?)
    };
    let session = mount(VIEW, false)?;
    assert_eq!(fs::read(m.join("notes"))?, b"inside");
    assert_eq!(fs::read(m.join("partial"))?, b"range");
    assert!(!m.join("Projects").try_exists()?);
    fs::create_dir(m.join("target"))?;
    fs::write(m.join("target/local"), "local")?;
    session.umount_and_join()?;
    let before = blobs(&state)?;
    assert_eq!(before.len(), 2);
    let session = mount("/", false)?;
    let through = m.join(&VIEW[1..]);
    assert_eq!(fs::read(through.join("notes"))?, b"inside");
    assert_eq!(fs::read(through.join("partial"))?, b"range");
    assert_eq!(fs::read(through.join("target/local"))?, b"local");
    assert_eq!(blobs(&state)?, before);
    assert_eq!(fs::read(m.join("notes"))?, b"outside");
    session.umount_and_join()?;
    mount(VIEW, false)?.umount_and_join()?;
    let session = mount(VIEW, true)?;
    assert_eq!(fs::read(m.join("partial"))?, b"range");
    fs::write(m.join("notes"), "offline")?;
    session.umount_and_join()?;
    assert_eq!(Cache::live_status(&state)?[0].path, "/notes");
    assert_eq!(open()?.pending()?[0].path, format!("{VIEW}/notes"));
    assert!(open()?.bind(&View::new(&remote, "/")).is_err());
    let session = mount(VIEW, false)?;
    fs::create_dir(m.join("empty"))?;
    fs::remove_dir(m.join("empty"))?;
    fs::write(m.join("temp"), "created")?;
    fs::rename(m.join("temp"), m.join("final"))?;
    session.umount_and_join()?;
    assert_eq!(fs::read(folder.join("notes"))?, b"offline");
    assert_eq!(fs::read(folder.join("final"))?, b"created");
    assert_eq!(fs::read(remote.join("notes"))?, b"outside");
    assert!(!folder.join("target").exists());
    open()?.unpin("/notes")?;
    Ok(())
}
