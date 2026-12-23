//! Exercise a folder-scoped backend with the same relative-path contract
//! as Graph, including the one-time conversion from old profile databases.
use anyhow::{Result, ensure};
use onedrive_fuse::{
    cache::{Cache, Window},
    drive::{Drive, Folder, Item, Listing, Local, Replacement, Version},
    fs::Mount,
    local_only::Rules,
};
use rusqlite::Connection;
use std::{
    fs::{self, File},
    path::Path,
    time::Duration,
};

const VIEW: &str = "/Projects/α%_";
const SIBLING: &str = "/Projects/α%_2";
const LIMIT: u64 = 1024 * 1024;

struct View {
    local: Local,
    path: &'static str,
}

impl View {
    fn new(root: &Path, path: &'static str) -> Self {
        Self {
            local: Local(root.join(&path[1..])),
            path,
        }
    }
}

impl Drive for View {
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
        self.local.read_range(path, item, offset, buf)
    }
    fn upload(&self, path: &str, v: Option<&Version>, file: &Path) -> Result<Item> {
        self.local.upload(path, v, file)
    }
    fn mkdir(&self, path: &str) -> Result<()> {
        self.local.mkdir(path)
    }
    fn rename(
        &self,
        from: &str,
        to: &str,
        v: &Version,
        replace: Option<Replacement<'_>>,
    ) -> Result<Item> {
        self.local.rename(from, to, v, replace)
    }
    fn remove_file(&self, path: &str, v: &Version) -> Result<()> {
        self.local.remove_file(path, v)
    }
    fn remove_dir(&self, path: &str, v: &Version) -> Result<()> {
        self.local.remove_dir(path, v)
    }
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
