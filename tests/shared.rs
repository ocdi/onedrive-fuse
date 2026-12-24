//! Two independent drives; only the shared read APIs can touch the owner.
use anyhow::{Result, bail};
use onedrive_fuse::{
    cache::Cache,
    drive::{Drive, Item, Listing, Local, Replacement, Shortcut, Shortcuts, Version, error, split},
    fs::Mount,
};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::unix::fs::{FileExt, symlink},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

#[derive(Default)]
struct Access {
    revoked: AtomicBool,
    bytes: AtomicUsize,
    aliases: Mutex<BTreeMap<String, Shortcut>>,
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
    fn list_with_shortcuts(&self, path: &str) -> Result<(Listing, Shortcuts)> {
        let mut links = Shortcuts::new();
        for (p, link) in self.access.aliases.lock().unwrap().iter() {
            let (dir, name) = split(p);
            if path == dir {
                links.insert(name.into(), link.clone());
            }
        }
        Ok((self.list(path)?, links))
    }
    fn verify_shortcut(&self, path: &str, link: &Shortcut) -> Result<()> {
        if self.access.revoked.load(Ordering::Acquire) {
            bail!(error(libc::EACCES));
        }
        if self.access.aliases.lock().unwrap().get(path) != Some(link) {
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
    ) -> Result<()> {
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
