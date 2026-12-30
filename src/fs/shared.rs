//! Shortcut projection. Virtual inodes never enter the ordinary
//! path index, upload queue, pin traversal or cache of file contents.
use super::{DirectoryPage, Mount, Node, error, split, valid_name};
use crate::drive::{Drive, Item, Listing, Shortcut, Shortcuts};
use anyhow::{Result, bail, ensure};
use fuser::{FileAttr, FileHandle, FileType, INodeNo, OpenFlags};
use parking_lot::{Mutex, RwLock};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicI64, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

pub(super) mod browse;
mod feed;
pub(crate) mod reads;
mod writes;

const BASE: &str = "/.shared-dest";
// GIO sorts directory batches by inode using a signed 32-bit difference.
// Keep the low bits apart too: Files processes the batch in reverse order,
// so ordinary folder counts generally run before cold owner listings.
const FIRST: u64 = (1 << 62) - (1 << 30);
pub(super) const CATALOG: INodeNo = INodeNo(FIRST);

pub(super) fn virtual_ino(ino: INodeNo) -> bool {
    (FIRST..super::TRACKER_MARKER.0).contains(&ino.0)
}

fn join(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches('/'))
}

#[derive(Clone, PartialEq, Eq)]
struct Alias {
    link: Shortcut,
    key: String,
}

pub(super) struct PreviewFolder {
    shared: Arc<Shared>,
    alias: String,
    owner: Alias,
    revision: u64,
}

impl PreviewFolder {
    pub(super) fn check(&self, path: &str) -> Result<()> {
        self.shared.writers.available(&self.owner.key, path)?;
        let reg = self.shared.registry.read();
        ensure!(
            reg.revision(&self.owner.key) == self.revision
                && reg
                    .aliases
                    .get(&self.alias)
                    .is_some_and(|a| a.key == self.owner.key && a.link.id == self.owner.link.id),
            error(libc::ESTALE)
        );
        Ok(())
    }

    pub(super) fn fetch(&self, drive: &dyn Drive, path: &str, item: &Item) -> Result<Vec<u8>> {
        let verify = || {
            self.check(path)?;
            drive
                .verify_thumbnail_shortcut(&self.alias, &self.owner.link)
                .inspect_err(|e| self.shared.invalidate_denied(&self.owner.key, e))?;
            self.check(path)
        };
        verify()?;
        let bytes = drive
            .shared_thumbnail(&self.owner.link, path, item)
            .inspect_err(|e| self.shared.invalidate_denied(&self.owner.key, e))?;
        verify()?;
        Ok(bytes)
    }
}

#[derive(Clone)]
struct Entry {
    ino: INodeNo,
    parent: INodeNo,
    key: String,
    // Relative to the selected drive for links, to the owner folder otherwise.
    path: String,
    link: Option<String>,
    item: Item,
    children: Arc<Mutex<Option<browse::Snapshot>>>,
}

impl Entry {
    fn kind(&self) -> FileType {
        if self.link.is_some() {
            FileType::Symlink
        } else if self.item.folder {
            FileType::Directory
        } else {
            FileType::RegularFile
        }
    }

    fn link_text(&self) -> String {
        let levels = self.path.matches('/').count() - 1;
        format!("{}{}/{}", "../".repeat(levels), &BASE[1..], self.key)
    }
}

#[derive(Default)]
struct Registry {
    disabled: bool,
    aliases: BTreeMap<String, Alias>,
    issued: HashSet<String>,
    // A removed alias or refused request affects only its owner folder.
    // Discovering an unrelated shortcut must not evict every cached count.
    revisions: HashMap<String, u64>,
    feeds: HashMap<String, Arc<Mutex<feed::Feed>>>,
    failures: HashMap<String, std::time::Instant>,
    index: HashMap<(INodeNo, String), INodeNo>,
    entries: Vec<Arc<Entry>>,
}

#[test]
fn incoming_badges_require_complete_current_ranges_and_a_valid_listing() -> Result<()> {
    let shared = Shared::default();
    let mut reg = shared.registry.write();
    reg.aliases.insert(
        "/Team".into(),
        Alias {
            key: "key".into(),
            link: Shortcut {
                id: "alias".into(),
                drive: "drive".into(),
                folder: "folder".into(),
                destination: "Team".into(),
                owner: None,
            },
        },
    );
    let root = reg.register(
        CATALOG,
        "key",
        "/",
        None,
        Shared::placeholder(SystemTime::now(), true),
    );
    let folder = reg.register(
        root.ino,
        "key",
        "/Videos",
        None,
        Shared::placeholder(SystemTime::now(), true),
    );
    drop(reg);
    let mut item = Shared::placeholder(SystemTime::now(), false);
    item.size = 12;
    item.version = Some(crate::drive::Version {
        id: "file".into(),
        etag: "current".into(),
    });
    let key = crate::cache::Cache::shared_key("key", "/Videos/clip", &item)?;
    *folder.children.lock() = Some(browse::Snapshot::new(
        Listing::from([("clip".into(), item)]),
        0,
    ));
    let db = rusqlite::Connection::open_in_memory()?;
    let blobs = tempfile::tempdir()?;
    std::fs::write(blobs.path().join("first"), [0; 5])?;
    db.execute_batch(
        "CREATE TABLE ranges(path TEXT,id TEXT,etag TEXT,start INTEGER,size INTEGER,blob TEXT)",
    )?;
    db.execute(
        "INSERT INTO ranges VALUES (?1,'file','old',0,12,'old'),(?1,'file','current',0,5,'first')",
        [&key],
    )?;
    let names = |dir| -> Result<_> { Ok(shared.hints(dir, &db, blobs.path())?["cached"].clone()) };
    assert_eq!(names("/Team/Videos")?, serde_json::json!([]));
    db.execute(
        "INSERT INTO ranges VALUES (?,'file','current',5,7,'last')",
        [&key],
    )?;
    assert_eq!(names("/Team/Videos")?, serde_json::json!([]));
    std::fs::write(blobs.path().join("last"), [0; 6])?;
    assert_eq!(names("/Team/Videos")?, serde_json::json!([]));
    std::fs::write(blobs.path().join("last"), [0; 7])?;
    for path in ["/Team/Videos", "/.shared-dest/key/Videos"] {
        assert_eq!(names(path)?, serde_json::json!(["clip"]));
    }
    shared.invalidate_access("key");
    assert_eq!(names("/Team/Videos")?, serde_json::json!([]));
    Ok(())
}

#[test]
fn repeated_listing_retires_a_deleted_sibling_only_once() {
    let mut reg = Registry::default();
    let item = Shared::placeholder(SystemTime::now(), false);
    let clip = reg.register(CATALOG, "key", "/clip.mp4", None, item.clone());
    let removed = reg.register(CATALOG, "key", "/gone", None, item.clone());
    let listing = Listing::from([("clip.mp4".into(), item.clone())]);
    assert!(reg.retire_changed("key", "/", &listing));
    assert!(!reg.retire_changed("key", "/", &listing));
    assert_eq!(
        reg.register(CATALOG, "key", "/clip.mp4", None, item.clone())
            .ino,
        clip.ino
    );
    assert_ne!(
        reg.register(CATALOG, "key", "/gone", None, item).ino,
        removed.ino
    );
}

#[test]
fn relisting_a_revised_folder_retires_old_child_versions() {
    let mut reg = Registry::default();
    let mut parent = Shared::placeholder(SystemTime::now(), true);
    parent.version = Some(crate::drive::Version {
        id: "folder".into(),
        etag: "first".into(),
    });
    let first = reg.register(CATALOG, "key", "/dir", None, parent.clone());
    let mut file = Shared::placeholder(SystemTime::now(), false);
    reg.register(first.ino, "key", "/dir/file", None, file.clone());
    parent.version.as_mut().unwrap().etag = "next".into();
    let next = reg.register(CATALOG, "key", "/dir", None, parent);
    assert_ne!(first.ino, next.ino);
    file.version = Some(crate::drive::Version {
        id: "replacement".into(),
        etag: "new".into(),
    });
    let listing = Listing::from([("file".into(), file)]);
    assert!(reg.retire_changed(&next.key, &next.path, &listing));
    assert!(!reg.retire_changed(&next.key, &next.path, &listing));
}

#[test]
fn refreshed_thumbnail_keeps_shared_inode() {
    let mut reg = Registry::default();
    let mut item = Shared::placeholder(SystemTime::now(), false);
    item.has_thumbnail = Some(false);
    let first = reg.register(CATALOG, "key", "/photo.jpg", None, item.clone());
    item.has_thumbnail = Some(true);
    let refreshed = reg.register(CATALOG, "key", "/photo.jpg", None, item);
    assert_eq!(first.ino, refreshed.ino);
    assert_eq!(refreshed.item.has_thumbnail, Some(true));
}

impl Registry {
    fn badge_folder(&self, key: &str, relative: &str) -> Option<Arc<Entry>> {
        let mut ino = CATALOG;
        for name in std::iter::once(key).chain(relative.split('/').filter(|n| !n.is_empty())) {
            ino = *self.index.get(&(ino, name.to_owned()))?;
        }
        let entry = self.entries.get((ino.0 - FIRST - 1) as usize)?;
        (entry.key == key && entry.item.folder).then(|| entry.clone())
    }

    // Retire stale name mappings once. Open handles still own their
    // original entries, and an unchanged relisting won't invalidate again.
    fn retire_changed(&mut self, key: &str, parent: &str, listing: &Listing) -> bool {
        let before = self.index.len();
        self.index.retain(|(_, name), ino| {
            // A new folder eTag can give the same parent path a new inode.
            let old = &self.entries[(ino.0 - FIRST - 1) as usize];
            if old.key != key
                || old.link.is_some()
                || old.path == "/"
                || split(&old.path).0 != parent
            {
                return true;
            }
            listing.get(name).is_some_and(|new| {
                // register() carries the child snapshot and its in-flight
                // refresh across eTag changes of the same folder.
                new.folder == old.item.folder
                    && (new.version == old.item.version
                        || (new.folder
                            && matches!((&new.version, &old.item.version),
                        (Some(a), Some(b)) if a.id == b.id)))
            })
        });
        self.index.len() != before
    }

    fn revision(&self, key: &str) -> u64 {
        self.revisions.get(key).copied().unwrap_or_default()
    }

    fn register(
        &mut self,
        parent: INodeNo,
        key: &str,
        path: &str,
        link: Option<&str>,
        item: Item,
    ) -> Arc<Entry> {
        let name = if path == "/" { key } else { split(path).1 };
        let index = (parent, name.to_owned());
        let mut children = None;
        if let Some(&ino) = self.index.get(&index) {
            let old = &mut self.entries[(ino.0 - FIRST - 1) as usize];
            if old.key == key
                && old.path == path
                && old.link.as_deref() == link
                && old.item.version == item.version
                && old.item.folder == item.folder
            {
                if old.item.has_thumbnail != item.has_thumbnail {
                    Arc::make_mut(old).item.has_thumbnail = item.has_thumbnail;
                }
                return old.clone();
            }
            // An edit below a folder may also change its eTag. Keep the new
            // version for conditional mutations, but share the listing and
            // pending refresh for this exact folder at the same path.
            if item.folder
                && old.item.folder
                && old.key == key
                && old.path == path
                && let (Some(a), Some(b)) = (&old.item.version, &item.version)
                && a.id == b.id
            {
                children = Some(old.children.clone());
            }
        }
        let ino = INodeNo(FIRST + 1 + self.entries.len() as u64);
        let entry = Arc::new(Entry {
            ino,
            parent,
            key: key.into(),
            path: path.into(),
            link: link.map(str::to_owned),
            item,
            children: children.unwrap_or_default(),
        });
        self.entries.push(entry.clone());
        self.index.insert(index, ino);
        entry
    }

    fn current(&self, entry: &Entry) -> bool {
        if let Some(id) = &entry.link {
            self.aliases
                .get(&entry.path)
                .is_some_and(|a| a.link.id == *id && a.key == entry.key)
        } else {
            self.aliases.values().any(|a| a.key == entry.key)
        }
    }
}

#[derive(Default)]
pub(crate) struct Shared {
    recent: super::cancelled::Recent,
    registry: RwLock<Registry>,
    cache: std::sync::Weak<crate::cache::Cache>,
    writable: bool,
    writers: writes::Writers,
    next_handle: AtomicU64,
    // A failed access check invalidates read-ahead on other open handles,
    // including those reached through a different alias.
    read_epochs: Mutex<HashMap<String, u64>>,
    pub(crate) revision: AtomicI64,
}

impl Shared {
    pub(crate) fn incoming_directory(&self, dir: &str) -> bool {
        let path = std::path::Path::new(dir);
        path.starts_with(BASE)
            || self
                .registry
                .read()
                .aliases
                .keys()
                .any(|alias| path.starts_with(alias))
    }

    fn read_epoch(&self, key: &str) -> u64 {
        self.read_epochs
            .lock()
            .get(key)
            .copied()
            .unwrap_or_default()
    }

    fn invalidate_reads(&self, key: &str) {
        *self.read_epochs.lock().entry(key.to_owned()).or_default() += 1;
    }

    fn entry(&self, ino: INodeNo) -> Result<Arc<Entry>> {
        let reg = self.registry.read();
        reg.entries
            .get(ino.0.wrapping_sub(FIRST + 1) as usize)
            .filter(|e| reg.current(e))
            .cloned()
            .ok_or_else(|| error(libc::ESTALE))
    }

    fn catalog(&self) -> bool {
        !self.registry.read().aliases.is_empty()
    }

    pub(super) fn forget(&self, dir: &str) {
        let mut reg = self.registry.write();
        let mut removed = HashSet::new();
        let before = reg.aliases.len();
        let Registry {
            aliases, revisions, ..
        } = &mut *reg;
        aliases.retain(|path, alias| {
            if std::path::Path::new(path).starts_with(dir) {
                *revisions.entry(alias.key.clone()).or_default() += 1;
                removed.insert(alias.key.clone());
                return false;
            }
            true
        });
        if reg.aliases.len() != before {
            for key in &removed {
                self.invalidate_reads(key);
            }
            self.revision.fetch_add(1, Ordering::Release);
        }
        drop(reg);
        for key in removed {
            self.purge(&key, None);
        }
    }

    // The root needs frequent collision checks. A shortcut's own ID
    // is absent from the ordinary member index used by delta deletions.
    pub(super) fn needs_short_ttl(&self, dir: &str) -> bool {
        dir == "/"
            || self
                .registry
                .read()
                .aliases
                .keys()
                .any(|path| split(path).0 == dir)
    }

    pub(crate) fn protected(&self, path: &str) -> bool {
        let reg = self.registry.read();
        !reg.aliases.is_empty()
            && (path == BASE
                || path.starts_with("/.shared-dest/")
                || std::path::Path::new(path)
                    .ancestors()
                    .any(|p| p.to_str().is_some_and(|p| reg.aliases.contains_key(p))))
    }

    // Ordinary operations arrive by name, even for virtual links. Never
    // let a pending save, local-only rule or case alias shadow a shortcut.
    pub(super) fn guard_mutation(&self, path: &str, tree: bool) -> Result<()> {
        self.guard_real(path)?;
        let reg = self.registry.read();
        let path = path.to_lowercase();
        let path = std::path::Path::new(&path);
        if (!reg.disabled && path.starts_with(BASE))
            || reg.aliases.keys().any(|alias| {
                let alias = alias.to_lowercase();
                path.starts_with(&alias) || (tree && std::path::Path::new(&alias).starts_with(path))
            })
        {
            bail!(error(libc::EPERM));
        }
        Ok(())
    }

    // Desktop requests only see the last published metadata. Never reveal
    // Graph IDs, credentials or transfer URLs, or fetch anything from here.
    pub(crate) fn hints(
        &self,
        dir: &str,
        db: &rusqlite::Connection,
        blobs: &std::path::Path,
    ) -> Result<serde_json::Value> {
        let reg = self.registry.read();
        if reg.aliases.is_empty() {
            return Ok(serde_json::Value::Null);
        }
        let info = |a: &Alias| {
            serde_json::json!({
                "destination": a.link.destination, "owner": a.link.owner,
                "writable": self.writable,
            })
        };
        let mut links = BTreeMap::new();
        if dir == BASE {
            for a in reg.aliases.values() {
                links.insert(&a.key, info(a));
            }
            return Ok(serde_json::json!({"links": links, "catalog":true}));
        }
        let key = dir
            .strip_prefix("/.shared-dest/")
            .and_then(|s| s.split('/').next());
        let mut children = BTreeMap::new();
        for (path, a) in &reg.aliases {
            let relative = if key == Some(a.key.as_str()) {
                dir.strip_prefix(&format!("{BASE}/{}", a.key))
            } else if std::path::Path::new(dir).starts_with(path) {
                dir.strip_prefix(path)
            } else {
                None
            };
            if let Some(relative) = relative {
                let inside = info(a);
                let folder = reg.badge_folder(&a.key, relative);
                let revision = reg.revision(&a.key);
                drop(reg);
                let cached = match folder {
                    Some(folder) => self.cached_names(db, blobs, &folder, revision)?,
                    None => Vec::new(),
                };
                return Ok(serde_json::json!({"inside":inside, "cached":cached}));
            }
            let (parent, name) = split(path);
            if parent == dir {
                children.insert(name, info(a));
            }
        }
        Ok(serde_json::json!({"links":children, "root":dir == "/"}))
    }

    fn cached_names(
        &self,
        db: &rusqlite::Connection,
        blobs: &std::path::Path,
        folder: &Entry,
        revision: u64,
    ) -> Result<Vec<String>> {
        // Never wait behind an owner listing or hold its lock over SQL.
        let Some(children) = folder.children.try_lock() else {
            self.revision.fetch_add(1, Ordering::Release);
            return Ok(Vec::new());
        };
        let Some(snapshot) = children
            .as_ref()
            .filter(|s| s.revision == revision && !s.restored)
        else {
            return Ok(Vec::new());
        };
        let files: Vec<_> = snapshot
            .listing
            .iter()
            .filter(|(_, item)| !item.folder && item.size > 0 && item.version.is_some())
            .map(|(name, item)| (name.clone(), item.clone()))
            .collect();
        drop(children);
        let mut coverage = db.prepare_cached(
            "SELECT start,size,blob FROM ranges WHERE path=? AND id=? AND etag=? ORDER BY start",
        )?;
        let mut cached = Vec::new();
        for (name, item) in files {
            let path = join(&folder.path, &name);
            let key = crate::cache::Cache::shared_key(&folder.key, &path, &item)?;
            let version = item.version.unwrap();
            let mut rows = coverage.query(rusqlite::params![key, version.id, version.etag])?;
            let mut bytes = 0u64;
            while let Some(row) = rows.next()? {
                let start = row.get::<_, i64>(0)?;
                let len = row.get::<_, i64>(1)?;
                let blob = row.get::<_, String>(2)?;
                if u64::try_from(start).ok() != Some(bytes)
                    || len <= 0
                    || len as u64 > item.size - bytes
                    || !crate::drive::valid_name(&blob)
                    || !blobs
                        .join(blob)
                        .symlink_metadata()
                        .is_ok_and(|m| m.is_file() && m.len() == len as u64)
                {
                    bytes = 0;
                    break;
                }
                bytes += len as u64;
            }
            if bytes == item.size {
                cached.push(name);
            }
        }
        Ok(cached)
    }

    // Do not hold the registry across network operations. Multiple shortcuts
    // can authorize the same destination; one may have been removed remotely.
    fn verified(&self, drive: &dyn Drive, entry: &Entry) -> Result<Shortcut> {
        self.verified_alias(drive, entry).map(|(_, link)| link)
    }

    fn invalidate_denied(&self, key: &str, e: &anyhow::Error) {
        if e.downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error)
            .is_some_and(|code| {
                matches!(
                    code,
                    libc::EACCES | libc::EPERM | libc::ESTALE | libc::ENOENT
                )
            })
        {
            self.invalidate_access(key);
        }
    }

    fn invalidate_access(&self, key: &str) {
        let mut reg = self.registry.write();
        *reg.revisions.entry(key.into()).or_default() += 1;
        self.invalidate_reads(key);
        drop(reg);
        self.revision.fetch_add(1, Ordering::Release);
        self.purge(key, None);
    }

    fn verified_alias(&self, drive: &dyn Drive, entry: &Entry) -> Result<(String, Shortcut)> {
        self.check_aliases(entry, |path, link| {
            drive.verify_shortcut(path, link)?;
            Ok(link.clone())
        })
    }

    fn check_aliases<T>(
        &self,
        entry: &Entry,
        verify: impl Fn(&str, &Shortcut) -> Result<T>,
    ) -> Result<(String, T)> {
        let candidates: Vec<_> = self
            .registry
            .read()
            .aliases
            .iter()
            .filter(|(_, a)| a.key == entry.key)
            .map(|(path, a)| (path.clone(), a.link.clone()))
            .collect();
        let mut failure = error(libc::ESTALE);
        for (path, link) in candidates {
            match verify(&path, &link) {
                Ok(value) if self.registry.read().current(entry) => return Ok((path, value)),
                Ok(_) => break,
                Err(e)
                    if matches!(
                        e.downcast_ref::<std::io::Error>()
                            .and_then(std::io::Error::raw_os_error),
                        Some(libc::EINTR | libc::ECANCELED)
                    ) =>
                {
                    return Err(e);
                }
                Err(e) if e.is::<crate::drive::RetryAfter>() => {
                    failure = e;
                    break;
                }
                Err(e) => failure = e,
            }
        }
        self.invalidate_access(&entry.key);
        Err(failure)
    }

    pub(super) fn publish(
        &self,
        cache: &crate::cache::Cache,
        dir: &str,
        items: &Listing,
        links: &Shortcuts,
    ) -> Result<()> {
        let path = cache.relative(dir)?;
        if self.registry.read().disabled {
            return Ok(());
        }
        let mut occupied = HashSet::new();
        if path == "/" || !links.is_empty() {
            // A pending move can hide the source from the overlay. Either
            // spelling still counts as occupied for namespace protection.
            let mut local = Listing::new();
            cache.overlay(dir, &mut local)?;
            let db = cache.lookup.lock();
            let mut roots = db.prepare_cached("SELECT path FROM local_dirs")?;
            for row in roots.query_map([], |r| r.get::<_, String>(0))? {
                let root = row?;
                let (parent, name) = split(&root);
                if parent == dir {
                    occupied.insert(name.to_lowercase());
                }
            }
            occupied.extend(
                items
                    .keys()
                    .chain(local.keys())
                    .map(|name| name.to_lowercase()),
            );
        }
        if path == "/"
            && (occupied.contains(&BASE[1..])
                || links.keys().any(|n| n.eq_ignore_ascii_case(&BASE[1..])))
        {
            let mut reg = self.registry.write();
            if !reg.disabled {
                eprintln!("Shared shortcuts disabled: the mount already contains .shared-dest");
                reg.disabled = true;
                let keys: HashSet<_> = reg.aliases.values().map(|a| a.key.clone()).collect();
                reg.aliases.clear();
                for key in &keys {
                    self.invalidate_reads(key);
                }
                self.revision.fetch_add(1, Ordering::Release);
                drop(reg);
                for key in keys {
                    self.purge(&key, None);
                }
            }
            return Ok(());
        }
        let mut fresh = BTreeMap::new();
        if !links.is_empty() {
            let mut db = cache.db.lock();
            let tx = db.transaction()?;
            for (name, link) in links {
                if !valid_name(name) || occupied.contains(&name.to_lowercase()) {
                    continue;
                }
                let ids = [&link.drive, &link.folder];
                tx.execute(
                    "INSERT OR IGNORE INTO shared_keys(drive,folder,key)
                    VALUES(?1,?2,lower(hex(randomblob(16))))",
                    ids,
                )?;
                let key: String = tx.query_row(
                    "SELECT key FROM shared_keys WHERE drive=? AND folder=?",
                    ids,
                    |r| r.get(0),
                )?;
                ensure!(
                    key.len() == 32 && key.bytes().all(|c| c.is_ascii_hexdigit()),
                    "Invalid shortcut key"
                );
                fresh.insert(
                    join(path, name),
                    Alias {
                        key,
                        link: link.clone(),
                    },
                );
            }
            tx.commit()?;
        }
        let mut reg = self.registry.write();
        if reg.disabled {
            return Ok(());
        }
        // Drop descendants of a folder that has disappeared or changed type.
        let prefix = join(path, "");
        let mut changed = false;
        let mut removed = HashSet::new();
        let Registry {
            aliases, revisions, ..
        } = &mut *reg;
        aliases.retain(|p, old| match p.strip_prefix(&prefix) {
            Some(tail) => {
                let keep = match tail.split_once('/') {
                    Some((first, _)) => items.get(first).is_some_and(|i| i.folder),
                    None => fresh.get_mut(p).is_some_and(|next| {
                        if old.key != next.key || old.link.id != next.link.id {
                            return false;
                        }
                        // Restored links omit display labels. Filling them in
                        // must not invalidate the owner's in-flight checks.
                        if next.link.destination.is_empty() {
                            *next = old.clone();
                        }
                        changed |= next != old;
                        true
                    }),
                };
                if !keep {
                    *revisions.entry(old.key.clone()).or_default() += 1;
                    removed.insert(old.key.clone());
                    changed = true;
                }
                keep
            }
            None => true,
        });
        if !changed && fresh.keys().all(|p| reg.aliases.contains_key(p)) {
            return Ok(());
        }
        reg.issued.extend(fresh.values().map(|a| a.key.clone()));
        reg.aliases.extend(fresh);
        for key in &removed {
            self.invalidate_reads(key);
        }
        self.revision.fetch_add(1, Ordering::Release);
        drop(reg);
        for key in removed {
            self.purge(&key, None);
        }
        Ok(())
    }

    fn placeholder(started: SystemTime, folder: bool) -> Item {
        Item {
            version: None,
            has_thumbnail: None,
            shared: true,
            modified: started,
            size: 0,
            folder,
        }
    }

    pub(super) fn extra(
        &self,
        mount: &Mount,
        parent: &Node,
        only: Option<&str>,
    ) -> Result<BTreeMap<String, (INodeNo, FileType)>> {
        let dir = mount.cache.relative(&parent.path)?;
        let mut result = BTreeMap::new();
        let mut reg = self.registry.write();
        if dir == "/" && !reg.aliases.is_empty() && only.is_none_or(|name| name == &BASE[1..]) {
            result.insert(BASE[1..].into(), (CATALOG, FileType::Directory));
        }
        let aliases: Vec<_> = if let Some(name) = only {
            reg.aliases
                .get_key_value(&join(dir, name))
                .into_iter()
                .map(|(p, a)| (p.clone(), a.clone()))
                .collect()
        } else {
            reg.aliases
                .iter()
                .filter(|(p, _)| split(p).0 == dir)
                .map(|(p, a)| (p.clone(), a.clone()))
                .collect()
        };
        for (path, a) in aliases {
            let entry = reg.register(
                parent.ino,
                &a.key,
                &path,
                Some(&a.link.id),
                Self::placeholder(mount.started, false),
            );
            result.insert(split(&path).1.to_owned(), (entry.ino, FileType::Symlink));
        }
        Ok(result)
    }

    pub(super) fn guard_real(&self, path: &str) -> Result<()> {
        // An in-flight symlink walk must not land in a newly arrived real
        // directory, even if it contains the exact previously issued key.
        let (dir, name) = split(path);
        if dir == BASE && self.registry.read().issued.contains(name) {
            bail!(error(libc::ESTALE));
        }
        Ok(())
    }

    pub(super) fn attr(&self, mount: &Mount, ino: INodeNo) -> Result<FileAttr> {
        if ino == CATALOG && self.catalog() {
            let mut attr = mount.item_attr(ino, Self::placeholder(mount.started, true));
            attr.perm = 0o500;
            return Ok(attr);
        }
        let entry = self.entry(ino)?;
        let mut attr = mount.item_attr(ino, entry.item.clone());
        if let Some(size) = self.writers.size(ino) {
            attr.size = size;
            attr.blocks = size.div_ceil(512);
        } else if let (Some(provider), Some(shared)) = (&mount.thumbnails, &mount.shared)
            && super::thumbnails::eligible(&entry.path, &entry.item)
        {
            let reg = self.registry.read();
            let revision = reg.revision(&entry.key);
            let aliases: Vec<_> = reg
                .aliases
                .iter()
                .filter(|(_, a)| a.key == entry.key)
                .take(3)
                .map(|(path, a)| (path.clone(), a.clone()))
                .collect();
            drop(reg);
            // FUSE sees the resolved path. GIO can use either spelling.
            for (index, (alias, owner)) in aliases.into_iter().enumerate() {
                let source = Arc::new(PreviewFolder {
                    shared: shared.clone(),
                    alias: alias.clone(),
                    owner,
                    revision,
                });
                provider.offer_at(
                    &entry.path,
                    &format!("{alias}{}", entry.path),
                    &entry.item,
                    Some(source.clone()),
                    index == 0,
                );
                if index == 0 {
                    provider.offer_at(
                        &entry.path,
                        &format!("{BASE}/{}{}", entry.key, entry.path),
                        &entry.item,
                        Some(source),
                        false,
                    );
                }
            }
        }
        if entry.link.is_some() {
            attr.kind = FileType::Symlink;
            attr.size = entry.link_text().len() as u64;
            attr.perm = 0o777;
        }
        Ok(attr)
    }

    pub(super) fn readlink(&self, ino: INodeNo) -> Result<String> {
        let entry = self.entry(ino)?;
        if entry.link.is_none() {
            bail!(error(libc::EINVAL));
        }
        Ok(entry.link_text())
    }

    fn fetch_children(&self, drive: &dyn Drive, entry: &Entry, link: &Shortcut) -> Result<Listing> {
        let folder_id = entry
            .item
            .version
            .as_ref()
            .map_or(link.folder.as_str(), |v| v.id.as_str());
        drive
            .shared_children(link, &entry.path, folder_id)
            .inspect(|listing| {
                // A background listing may learn of a replacement or removal
                // before the next lookup assigns a new inode.
                let mut reg = self.registry.write();
                if reg.retire_changed(&entry.key, &entry.path, listing) {
                    self.invalidate_reads(&entry.key);
                }
            })
            .inspect_err(|e| {
                self.invalidate_access(&entry.key);
                if entry.path == "/"
                    && e.downcast_ref::<std::io::Error>()
                        .and_then(std::io::Error::raw_os_error)
                        == Some(libc::EINVAL)
                {
                    self.registry
                        .write()
                        .failures
                        .insert(entry.key.clone(), std::time::Instant::now());
                }
            })
    }

    fn children(
        &self,
        mount: &Mount,
        ino: INodeNo,
        only: Option<&str>,
        browse: bool,
    ) -> Result<(INodeNo, BTreeMap<String, Arc<Entry>>)> {
        let mut children = BTreeMap::new();
        if ino == CATALOG {
            // A recursive cleanup of the mount must not descend into other
            // people's drives. Generated symlinks resolve by exact key.
            if self.writable && only.is_none() {
                return Ok((INodeNo(1), children));
            }
            let mut reg = self.registry.write();
            let keys: HashSet<_> = reg.aliases.values().map(|a| a.key.clone()).collect();
            for key in keys {
                if only.is_none_or(|n| n == key) {
                    let entry =
                        reg.register(ino, &key, "/", None, Self::placeholder(mount.started, true));
                    children.insert(key, entry);
                }
            }
            return Ok((INodeNo(1), children));
        }
        let entry = self.entry(ino)?;
        if !entry.item.folder {
            bail!(error(libc::ENOTDIR));
        }
        let mut cached = entry.children.lock();
        let revision = self.registry.read().revision(&entry.key);
        let ttl = mount.ttl.min(Duration::from_secs(15));
        if mount.drive.disconnected()
            && cached.as_ref().is_none_or(|snapshot| {
                snapshot.revision != revision || snapshot.restored || snapshot.age() >= ttl
            })
        {
            bail!(error(libc::ENETDOWN));
        }
        if browse && mount.shared_refresh.is_some() {
            if self
                .registry
                .read()
                .failures
                .get(&entry.key)
                .is_some_and(|t| t.elapsed() < ttl)
            {
                bail!(error(libc::EINVAL));
            }
            if cached.is_none() && revision == 0 {
                *cached = browse::Snapshot::restore(&mount.cache, &entry)?;
                // Older snapshots can be renewed by delta indefinitely without
                // ever asking the owner for thumbnail metadata.
                if mount.thumbnails.is_some()
                    && cached.as_ref().is_some_and(|s| {
                        s.listing.values().any(|i| !i.folder)
                            && !s.listing.values().any(|i| i.has_thumbnail.is_some())
                    })
                {
                    // Keep counts available while the background worker relists.
                    cached.as_mut().unwrap().generation = None;
                }
            }
        }
        let reuse = cached.as_mut().is_some_and(|snapshot| {
            snapshot.revision == revision
                && ((!snapshot.restored && snapshot.age() < ttl)
                    || (browse
                        && mount
                            .shared_refresh
                            .as_ref()
                            .is_some_and(|worker| worker.schedule(&entry, snapshot))))
        });
        if !reuse {
            let previous = cached.take();
            let snapshot = if browse && mount.shared_refresh.is_some() {
                let prior = previous
                    .as_ref()
                    .filter(|s| s.revision == revision)
                    .map(|s| s.stamp());
                let update = self.check_listing(&*mount.drive, &entry, revision, ttl, prior)?;
                update.apply(previous, revision)
            } else {
                let link = self.verified(&*mount.drive, &entry)?;
                let listing = self.fetch_children(&*mount.drive, &entry, &link)?;
                browse::Snapshot::new(listing, revision)
            };
            if mount.shared_refresh.is_some() {
                snapshot.persist(self, &mount.cache, &entry)?;
            }
            *cached = Some(snapshot);
            self.revision.fetch_add(1, Ordering::Release);
        }
        let listing = &cached.as_ref().unwrap().listing;
        let mut reg = self.registry.write();
        if !reg.current(&entry) || reg.revision(&entry.key) != revision {
            bail!(error(libc::ESTALE));
        }
        let mut add = |name: &str, item: &Item| {
            if valid_name(name) {
                let child = reg.register(
                    ino,
                    &entry.key,
                    &join(&entry.path, name),
                    None,
                    item.clone(),
                );
                children.insert(name.to_owned(), child);
            }
        };
        if let Some(name) = only {
            if let Some(item) = listing.get(name) {
                add(name, item);
            }
        } else {
            for (name, item) in listing {
                add(name, item);
            }
        }
        Ok((entry.parent, children))
    }

    pub(super) fn lookup(&self, mount: &Mount, parent: INodeNo, name: &str) -> Result<FileAttr> {
        let (_, entries) = self.children(mount, parent, Some(name), true)?;
        let child = entries.get(name).ok_or_else(|| error(libc::ENOENT))?;
        self.attr(mount, child.ino)
    }

    pub(super) fn page(
        &self,
        mount: &Mount,
        ino: INodeNo,
        page: Option<Arc<DirectoryPage>>,
    ) -> Result<Arc<DirectoryPage>> {
        let owner_revision = if ino == CATALOG {
            None
        } else {
            let entry = self.entry(ino)?;
            Some(self.registry.read().revision(&entry.key))
        };
        if let Some(page) = page {
            if owner_revision != page.owner_revision {
                bail!(error(libc::ESTALE));
            }
            return Ok(page);
        }
        let (parent, children) = self.children(mount, ino, None, true)?;
        let mut entries = Vec::with_capacity(children.len() + 2);
        entries.push((".".into(), ino, FileType::Directory));
        entries.push(("..".into(), parent, FileType::Directory));
        entries.extend(
            children
                .into_iter()
                .map(|(name, child)| (name, child.ino, child.kind())),
        );
        Ok(Arc::new(DirectoryPage {
            entries,
            owner_revision,
        }))
    }

    pub(super) fn open(
        &self,
        mount: &Mount,
        ino: INodeNo,
        flags: OpenFlags,
        pid: u32,
    ) -> Result<FileHandle> {
        if flags.0 & (libc::O_ACCMODE | libc::O_TRUNC) != libc::O_RDONLY {
            return self.open_writer(mount, ino, flags.0 & libc::O_TRUNC != 0, pid);
        }
        let entry = self.entry(ino)?;
        if entry.kind() != FileType::RegularFile {
            bail!(error(libc::EINVAL));
        }
        Ok(FileHandle(self.next_handle.fetch_add(1, Ordering::Relaxed)))
    }
}

impl Mount {
    pub fn with_shared_folders(mut self, enabled: bool) -> Result<Self> {
        if enabled {
            ensure!(
                !self.drive.offline(),
                "Shared folders require an online mount"
            );
            // Cache::bind has already checked the account and drive.
            self.cache.db.lock().execute_batch(
                "CREATE TABLE IF NOT EXISTS shared_keys(
                drive TEXT NOT NULL, folder TEXT NOT NULL, key TEXT UNIQUE NOT NULL,
                PRIMARY KEY(drive,folder))",
            )?;
            feed::init(&self.cache)?;
            let shared = Arc::new(Shared {
                writable: self.write,
                cache: Arc::downgrade(&self.cache),
                ..Default::default()
            });
            self.shared_reads = Some(reads::Pool::start(
                shared.clone(),
                self.drive.clone(),
                self.ttl,
            )?);
            self.shared = Some(shared);
        }
        Ok(self)
    }
}
