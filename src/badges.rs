//! Read-only, one directory per request. No FUSE locks, Graph calls, file
//! opens on the mount, or changes to the LRU when a desktop asks for status.
use crate::{
    cache::Cache,
    desktop,
    drive::{Version, split},
    scope,
};
use anyhow::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Statement, params};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

type Badges = BTreeMap<String, &'static str>;

// A selected folder stays active between transfers. Its workers can also
// cover the same path (a single-file pin), so count overlapping guards.
#[derive(Default)]
pub(crate) struct Downloads {
    paths: parking_lot::Mutex<BTreeMap<String, usize>>,
    revision: std::sync::atomic::AtomicI64,
}

pub(crate) struct Download<'a>(&'a Downloads, &'a str);

impl Downloads {
    pub(crate) fn start<'a>(&'a self, path: &'a str) -> Download<'a> {
        let mut paths = self.paths.lock();
        let count = paths.entry(path.into()).or_default();
        *count += 1;
        if *count == 1 {
            self.revision
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        Download(self, path)
    }
}

impl Drop for Download<'_> {
    fn drop(&mut self) {
        let mut paths = self.0.paths.lock();
        let count = paths.get_mut(self.1).unwrap();
        *count -= 1;
        if *count == 0 {
            paths.remove(self.1);
            self.0
                .revision
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
    }
}

// Older extensions still receive the original pair. The optional third
// request field asks only for local menu state, never a cache mutation.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Request {
    Status(String, Option<i64>),
    WithMenu(String, Option<i64>, bool),
    WithTargets(String, Option<i64>, bool, Vec<String>),
}

// Summaries need no timestamps. Avoid parsing RFC 3339 for every descendant.
#[derive(serde::Deserialize)]
struct Member {
    folder: bool,
    #[serde(default)]
    shared: bool,
    size: u64,
    version: Option<Version>,
}

#[derive(Default)]
struct Coverage {
    downloaded: bool,
    missing: bool,
    unknown: bool,
    evictable: bool,
}

// Bound extra work across sibling folders. Check the byte limit in SQLite
// before copying or decoding even one very large descendant listing.
const MAX_DESCENDANTS: usize = 50_000;
const MAX_TREE_BYTES: usize = 8 * 1024 * 1024;

struct Availability<'a> {
    listing: Statement<'a>,
    cached: Statement<'a>,
    remaining: usize,
    tree_bytes: usize,
    offline: bool,
}

impl<'a> Availability<'a> {
    fn new(db: &'a Connection, offline: bool) -> Result<Self> {
        Ok(Self {
            listing: db.prepare(
                "SELECT listing FROM directories WHERE path=? AND (checked>=0 OR (checked=-1 AND ?))
                 AND length(listing)<=?",
            )?,
            // Extents never overlap and stop at EOF. A pin only protects a
            // complete file blob, even if all bytes happen to be in ranges.
            cached: db.prepare(
                "SELECT CASE WHEN EXISTS(SELECT 1 FROM files WHERE path=?1 AND id=?2
                 AND etag=?3 AND size=?4 AND state='clean') THEN -1
                 ELSE coalesce((SELECT sum(size) FROM ranges
                    WHERE path=?1 AND id=?2 AND etag=?3),0) END",
            )?,
            remaining: MAX_DESCENDANTS,
            tree_bytes: MAX_TREE_BYTES,
            offline,
        })
    }

    fn children(
        &mut self,
        dir: &str,
        descendant: bool,
    ) -> Result<Option<BTreeMap<String, Member>>> {
        let limit = if descendant {
            self.tree_bytes as i64
        } else {
            i64::MAX
        };
        let bytes: Option<Vec<u8>> = self
            .listing
            .query_row(params![dir, self.offline, limit], |r| r.get(0))
            .optional()?;
        let Some(bytes) = bytes else { return Ok(None) };
        if descendant {
            self.tree_bytes -= bytes.len();
        }
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    fn file(&mut self, path: &str, item: Member, pinned: bool) -> Result<&'static str> {
        let Some(v) = item.version else {
            return Ok("unknown");
        };
        let bytes: i64 = self.cached.query_row(
            params![path, v.id, v.etag, i64::try_from(item.size)?],
            |r| r.get(0),
        )?;
        Ok(match bytes {
            -1 if pinned => "pinned",
            _ if item.size == 0 => "empty",
            -1 => "cached",
            n if n as u64 == item.size => "cached",
            0 => "online",
            _ => "partial",
        })
    }

    fn folder(
        &mut self,
        path: String,
        pinned: bool,
        local: &HashSet<String>,
    ) -> Result<&'static str> {
        if self.remaining == 0 {
            return Ok(if pinned { "snapshot" } else { "unknown" });
        }
        self.remaining -= 1;
        let mut tree = Coverage::default();
        let mut stack = vec![path];
        while let Some(dir) = stack.pop() {
            let Some(children) = self.children(&dir, true)? else {
                tree.unknown = true;
                continue;
            };
            if children.len() > self.remaining {
                tree.unknown = true;
                continue;
            }
            self.remaining -= children.len();
            for (name, item) in children {
                let child = format!("{dir}/{name}");
                if local.contains(&child) {
                    continue;
                }
                if item.folder {
                    stack.push(child);
                    continue;
                }
                match self.file(&child, item, pinned)? {
                    "pinned" => tree.downloaded = true,
                    "cached" => {
                        tree.downloaded = true;
                        tree.evictable = true;
                    }
                    "online" => tree.missing = true,
                    "partial" => return Ok("partial"),
                    "empty" => {}
                    _ => tree.unknown = true,
                }
                // The journal has already been checked for this subtree.
                if tree.downloaded && tree.missing {
                    return Ok("partial");
                }
            }
        }
        Ok(if tree.unknown {
            if tree.downloaded {
                "some"
            } else if pinned {
                "snapshot"
            } else {
                "unknown"
            }
        } else if tree.missing {
            "online"
        } else if pinned && !tree.evictable {
            "pinned"
        } else {
            "cached"
        })
    }
}

/// Report changes at the first visible component even when the listing
/// is dirty. A conflict below a folder must override its availability.
fn changes(db: &Connection, dir: &str) -> Result<Badges> {
    let mut result = Badges::new();
    let prefix = format!("{}/", dir.trim_end_matches('/'));
    let end = format!("{}0", dir.trim_end_matches('/'));
    let mut journal = db.prepare_cached(
        "SELECT path,state FROM files WHERE path>=?1 AND path<?2 AND state!='clean'
         UNION ALL SELECT path,state FROM pending_times WHERE path>=?1 AND path<?2
         UNION ALL SELECT path,state FROM pending_dirs WHERE path>=?1 AND path<?2
         UNION ALL SELECT path,state FROM pending_deletes WHERE path>=?1 AND path<?2
         UNION ALL SELECT path,state FROM pending_moves WHERE path>=?1 AND path<?2
         UNION ALL SELECT source,state FROM pending_moves WHERE source>=?1 AND source<?2 AND source_parent!=?3",
    )?;
    for row in journal.query_map(params![prefix, end, dir], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (path, state) = row?;
        let name = path[prefix.len()..].split('/').next().unwrap();
        let old = result.get(name).copied();
        let label = match (old, state.as_str()) {
            (Some("conflict"), _) | (_, "conflict") => "conflict",
            (Some("interrupted"), _) | (_, "interrupted") => "interrupted",
            (Some("locked"), _) | (_, "locked") => "locked",
            (_, "editing") if split(&path).0 == dir => "editing",
            _ => "pending",
        };
        result.insert(name.into(), label);
    }
    Ok(result)
}

pub(crate) struct Source {
    started: std::time::Instant,
    pub(crate) connectivity: Option<std::sync::Arc<crate::drive::Connectivity>>,
    pub(crate) folder_indexing: bool,
    pub(crate) sharing: bool,
    downloads: std::sync::Arc<Downloads>,
    pub(crate) shortcuts: Option<std::sync::Arc<crate::fs::shared::Shared>>,
    pub(crate) recycle_tree: bool,
    pub(crate) recycle_bin: Option<String>,
    database: PathBuf,
    root: String,
    offline: bool,
    snapshots: bool,
}

// A pending checked pin belongs to its original item, even when another
// file or folder has taken the same path. Share one snapshot across badges
// and the menu so they agree on which pins apply.
struct PinCoverage {
    pending: bool,
    applies: bool,
    replaced: bool,
}

fn pin_membership(db: &Connection) -> Result<BTreeMap<String, PinCoverage>> {
    let mut query = db.prepare_cached("SELECT path,pending,applies,replaced FROM pin_coverage")?;
    Ok(query
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                PinCoverage {
                    pending: r.get(1)?,
                    applies: r.get(2)?,
                    replaced: r.get(3)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

impl Source {
    pub(crate) fn new(cache: &Cache, offline: bool, snapshots: bool) -> Self {
        Self {
            started: std::time::Instant::now(),
            connectivity: None,
            downloads: cache.downloads.clone(),
            folder_indexing: false,
            sharing: false,
            shortcuts: None,
            recycle_tree: false,
            recycle_bin: None,
            database: cache.blobs.with_file_name("index.sqlite"),
            root: cache.root().into(),
            offline,
            snapshots,
        }
    }

    #[cfg(test)]
    fn directory(&self, db: &Connection, dir: &str) -> Result<Badges> {
        self.statuses(db, dir, &mut Vec::new(), &pin_membership(db)?)
    }

    fn statuses(
        &self,
        db: &Connection,
        dir: &str,
        shared: &mut Vec<String>,
        pins: &BTreeMap<String, PinCoverage>,
    ) -> Result<Badges> {
        let local = db
            .prepare_cached("SELECT path FROM local_dirs")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        if local.iter().any(|p| Path::new(dir).starts_with(p)) {
            return Ok(Badges::new());
        }
        let mut result = changes(db, dir)?;
        let active: HashSet<String> = self.downloads.paths.lock().keys().cloned().collect();
        let mut availability = Availability::new(db, self.offline)?;
        if self.snapshots
            && let Some(listing) = availability.children(dir, false)?
        {
            let inherited = Path::new(dir)
                .ancestors()
                .any(|p| pins.get(p.to_str().unwrap()).is_some_and(|pin| pin.applies));
            for (name, item) in listing {
                let path = format!("{}/{name}", dir.trim_end_matches('/'));
                if item.shared && !local.contains(&path) {
                    shared.push(name.clone());
                }
                if result.contains_key(&name) || local.contains(&path) {
                    continue;
                }
                let pinned = inherited || pins.get(&path).is_some_and(|pin| pin.applies);
                let status = if active.contains(&path) {
                    "downloading"
                } else if item.folder {
                    availability.folder(path, pinned, &local)?
                } else {
                    availability.file(&path, item, pinned)?
                };
                result.insert(name, status);
            }
        }
        for row in db
            .prepare_cached(
                "SELECT source FROM pending_moves WHERE source_parent=?1
                             UNION ALL SELECT path FROM pending_deletes WHERE parent=?1",
            )?
            .query_map([dir], |row| row.get::<_, String>(0))?
        {
            result.remove(split(&row?).1);
        }
        for path in local {
            let (parent, name) = split(&path);
            if parent == dir {
                result.insert(name.into(), "local");
            }
        }
        Ok(result)
    }

    // JSON [mount-relative directory, previous revision or null] -> [revision,
    // status by basename or null if unchanged]. One connection per request.
    fn reply(&self, db: &mut Connection, data: &[u8]) -> Result<Vec<u8>> {
        let (path, previous, menu, targets) = match serde_json::from_slice(data)? {
            Request::Status(path, rev) => (path, rev, false, Vec::new()),
            Request::WithMenu(path, rev, menu) => (path, rev, menu, Vec::new()),
            Request::WithTargets(path, rev, menu, targets) => (path, rev, menu, targets),
        };
        let dir = scope::absolute(&self.root, &path)?;
        // data_version is comparable only on this connection. Sample before
        // the read so a concurrent commit can at worst cause an extra refresh.
        let mut version: i64 = db.pragma_query_value(None, "data_version", |r| r.get(0))?;
        version = version.wrapping_add(
            self.downloads
                .revision
                .load(std::sync::atomic::Ordering::Acquire),
        );
        if let Some(s) = &self.shortcuts {
            version = version.wrapping_add(s.revision.load(std::sync::atomic::Ordering::Acquire));
            // Recheck blobs even without SQLite changes. Keep the tick after
            // alias removal so it cannot cancel the shortcut revision bump.
            if menu {
                version = version.wrapping_add((self.started.elapsed().as_secs() / 30) as i64);
            }
        }
        // Link changes need no SQLite write. Use the same sample for the
        // revision and menu, without relaxing snapshot checks on live mounts.
        let offline = self.offline || self.connectivity.as_ref().is_some_and(|c| c.disconnected());
        version = version.wrapping_mul(2) | i64::from(offline);
        if previous == Some(version) {
            return Ok(serde_json::to_vec(&(version, None::<Badges>))?);
        }
        let tx = db.transaction()?;
        let mut shared = Vec::new();
        let membership = pin_membership(&tx)?;
        let statuses = self.statuses(&tx, &dir, &mut shared, &membership)?;
        if !menu {
            return Ok(serde_json::to_vec(&(version, statuses))?);
        }
        let local: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM local_dirs WHERE path=?1 OR instr(?1,path||'/')=1)",
            [&dir],
            |r| r.get(0),
        )?;
        let mut inherited = false;
        let mut protected = false;
        let mut pins = Vec::new();
        let mut blocked = Vec::new();
        let mut retry = Vec::new();
        let mut replacements = Vec::new();
        for (pin, coverage) in membership {
            let (parent, name) = split(&pin);
            if Path::new(&dir).starts_with(&pin) {
                inherited |= coverage.applies;
                protected |= !coverage.replaced;
            } else if parent == dir {
                if coverage.applies {
                    pins.push(name.to_owned());
                    if coverage.pending {
                        retry.push(name.to_owned());
                    }
                } else {
                    blocked.push(name.to_owned());
                    if coverage.replaced {
                        replacements.push(name.to_owned());
                    }
                }
            }
        }
        let mut hints = serde_json::json!({
            "directory": path, "local": local, "offline": offline,
            "recycle_tree": self.recycle_tree,
            "sharing": self.sharing,
            "recycle_bin": self.recycle_bin,
            "pins": pins, "blocked_pins": blocked, "inherited": inherited, "shared": shared,
            "retry_pins": retry, "replacements": replacements, "protected_by_pin": protected,
            "shortcuts": self.shortcuts.as_ref().map(|s| s.hints(&path, &tx, &self.database.with_file_name("files"))).transpose()?,
        });
        if self.folder_indexing && !local {
            let mut excluded = Vec::new();
            let mut inherited = false;
            let mut query = tx.prepare_cached("SELECT path FROM search_exclusions WHERE root=?")?;
            for row in query.query_map([&self.root], |r| r.get::<_, String>(0))? {
                let rule = row?;
                let (parent, name) = split(&rule);
                inherited |= Path::new(&dir).starts_with(&rule);
                if parent == dir {
                    excluded.push(name.to_owned());
                }
            }
            hints["search_exclusions"] = serde_json::json!(excluded);
            hints["search_inherited"] = inherited.into();
            let mut folders = tx.prepare_cached(
                "SELECT m.name FROM members m JOIN directories d ON d.path=m.parent
                 WHERE m.parent=? AND m.folder=1 AND (d.checked>=0 OR (d.checked=-1 AND ?))",
            )?;
            hints["search_folders"] = serde_json::json!(
                folders
                    .query_map(params![dir, self.offline], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            );
        }
        // Only a context menu needs item identities. Keep the frequent
        // overlay requests and older clients on their original wire format.
        if !targets.is_empty() {
            anyhow::ensure!(targets.len() <= 256, "Invalid selection");
            let mut query =
                tx.prepare_cached("SELECT id,folder FROM members WHERE parent=? AND name=?")?;
            let mut entries = BTreeMap::new();
            for name in targets {
                if let Some(item) = query
                    .query_row(params![dir, name], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
                    })
                    .optional()?
                {
                    entries.insert(name, item);
                }
            }
            hints["targets"] = serde_json::to_value(entries)?;
        }
        let bytes = serde_json::to_vec(&(&version, &statuses, &hints))?;
        if bytes.len() > 8 * 1024 * 1024 && hints.get("search_folders").is_some() {
            // Preserve badges and existing actions for unusually large directories.
            for key in ["search_folders", "search_exclusions", "search_inherited"] {
                hints.as_object_mut().unwrap().remove(key);
            }
            return Ok(serde_json::to_vec(&(version, statuses, hints))?);
        }
        Ok(bytes)
    }

    pub(crate) fn listen(self, device: &str) -> Result<desktop::Server> {
        let mut db = Connection::open_with_flags(&self.database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(Duration::from_millis(100))?;
        desktop::listen("status", device, move |data, _| self.reply(&mut db, data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::{Drive, Local};
    use serde_json::{Value, json};
    use std::{fs, net::Shutdown};
    use std::{
        io::Write,
        os::{
            linux::net::SocketAddrExt,
            unix::net::{SocketAddr, UnixStream},
        },
    };

    #[test]
    fn replacement_does_not_inherit_pending_pin_or_unpin_action() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let local = Local(tmp.path().join("remote"));
        fs::create_dir(&local.0)?;
        fs::write(local.0.join("item"), "replacement")?;
        let cache = Cache::open(&tmp.path().join("state"), 10000)?;
        cache.bind(&local)?;
        let items = local.list("/")?;
        cache.store_directory("/", &items)?;
        cache.acquire(&local, "/item", Some(&items["item"]), false, false)?;
        cache.release("/item")?;
        let source = Source::new(&cache, false, true);
        {
            let mut db = cache.db.lock();
            db.execute_batch(
                "INSERT INTO pins VALUES('/item',2);
                INSERT INTO pin_targets VALUES('/item','original',0);",
            )?;
            let request = br#"["/",null,true,["item"]]"#;
            let reply: Value = serde_json::from_slice(&source.reply(&mut db, request)?)?;
            assert_eq!(reply[1]["item"], "cached");
            assert_eq!(reply[2]["pins"], json!([]));
            assert_eq!(reply[2]["blocked_pins"], json!(["item"]));
            assert_eq!(reply[2]["replacements"], json!(["item"]));
            assert_eq!(reply[2]["retry_pins"], json!([]));
            db.execute(
                "UPDATE pin_targets SET id=?",
                [&items["item"].version.as_ref().unwrap().id],
            )?;
            let reply: Value = serde_json::from_slice(&source.reply(&mut db, request)?)?;
            assert_eq!(reply[1]["item"], "pinned");
            assert_eq!(reply[2]["pins"], json!(["item"]));
            assert_eq!(reply[2]["blocked_pins"], json!([]));
            assert_eq!(reply[2]["retry_pins"], json!(["item"]));
        }
        cache.unpin("/item")?;
        assert!(pin_membership(&cache.db.lock())?.is_empty());
        Ok(())
    }

    #[test]
    fn replacement_badge_and_ancestor_protection_are_independent() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let local = Local(tmp.path().join("remote"));
        fs::create_dir_all(local.0.join("tree"))?;
        fs::write(local.0.join("tree/item"), "replacement")?;
        let cache = Cache::open(&tmp.path().join("state"), 10000)?;
        cache.bind(&local)?;
        cache.store_directory("/", &local.list("/")?)?;
        let items = local.list("/tree")?;
        cache.store_directory("/tree", &items)?;
        cache.acquire(&local, "/tree/item", Some(&items["item"]), false, false)?;
        cache.release("/tree/item")?;
        let source = Source::new(&cache, false, true);
        let mut db = cache.db.lock();
        db.execute_batch(
            "INSERT INTO pins VALUES('/tree',2);
            INSERT INTO pin_targets VALUES('/tree','original',1);",
        )?;
        for (checked, protected) in [(-2, true), (-1, true), (1, false)] {
            db.execute("UPDATE directories SET checked=? WHERE path='/'", [checked])?;
            let reply: Value = serde_json::from_slice(
                &source.reply(&mut db, br#"["/tree",null,true,["item"]]"#)?,
            )?;
            assert_eq!(reply[1]["item"], "cached");
            assert_eq!(reply[2]["inherited"], false);
            assert_eq!(reply[2]["protected_by_pin"], protected);
        }
        Ok(())
    }

    #[test]
    fn a_new_etag_keeps_the_badge_only_for_matching_file_content() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let local = Local(tmp.path().join("remote"));
        fs::create_dir(&local.0)?;
        let names = [
            "same",
            "replaced",
            "changed",
            "resized",
            "unknown",
            "truncated",
        ];
        for name in names {
            fs::write(local.0.join(name), "video")?;
        }
        let cache = Cache::open(&tmp.path().join("state"), 10000)?;
        cache.bind(&local)?;
        let mut items = local.list("/")?;
        for (name, item) in &mut items {
            item.content = Some(Box::new(crate::drive::FileContent {
                tag: Some("bytes".into()),
                sha1: None,
                quick_xor: None,
            }));
            let path = format!("/{name}");
            cache.acquire(&local, &path, Some(item), false, false)?;
            cache.release(&path)?;
        }
        cache.store_directory("/", &items)?;
        for (name, item) in &mut items {
            let v = item.version.as_mut().unwrap();
            v.etag = "new".into();
            match name.as_str() {
                "replaced" => v.id.push('x'),
                "changed" => item.content.as_mut().unwrap().tag = Some("other".into()),
                "resized" => item.size += 1,
                "unknown" => item.content = None,
                "truncated" => {
                    let blob: String = cache.db.lock().query_row(
                        "SELECT blob FROM files WHERE path='/truncated'",
                        [],
                        |r| r.get(0),
                    )?;
                    fs::write(cache.blobs.join(blob), b"")?;
                }
                _ => (),
            }
        }
        cache.store_directory("/", &items)?;
        let states = Source::new(&cache, false, true).directory(&cache.db.lock(), "/")?;
        for name in names {
            assert_eq!(
                states[name],
                if name == "same" { "cached" } else { "online" },
                "{name}"
            );
        }
        Ok(())
    }

    #[test]
    fn availability_requires_matching_versions_and_whole_files_or_ranges() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let local = Local(tmp.path().join("remote"));
        fs::create_dir_all(local.0.join("folder"))?;
        for name in ["old", "part", "whole", "open", "pin"] {
            fs::write(local.0.join(name), "1234")?;
        }
        let cache = Cache::open(&tmp.path().join("state"), 10000)?;
        cache.bind(&local)?;
        let mut items = local.list("/")?;
        items.get_mut("pin").unwrap().shared = true;
        cache.store_directory("/", &items)?;
        for name in ["old", "open", "pin"] {
            cache.acquire(
                &local,
                &format!("/{name}"),
                Some(&items[name]),
                false,
                false,
            )?;
        }
        let db = cache.db.lock();
        db.execute_batch(
            "UPDATE files SET etag='stale' WHERE path='/old';
                          INSERT INTO pins VALUES('/pin',1),('/open',0),('/folder',1);",
        )?;
        for (name, offset) in [("part", 0), ("whole", 0), ("whole", 2)] {
            let v = items[name].version.as_ref().unwrap();
            db.execute(
                "INSERT INTO ranges VALUES(?,?,?,?,2,?,0,4)",
                params![
                    format!("/{name}"),
                    v.id,
                    v.etag,
                    offset,
                    format!("{name}{offset}")
                ],
            )?;
        }
        let source = Source::new(&cache, false, true);
        let mut shared = Vec::new();
        source.statuses(&db, "/", &mut shared, &pin_membership(&db)?)?;
        assert_eq!(shared, ["pin"]);
        let states = source.directory(&db, "/")?;
        assert_eq!(states["old"], "online");
        assert_eq!(states["part"], "partial");
        assert_eq!(states["whole"], "cached");
        assert_eq!(states["open"], "pinned");
        assert_eq!(states["pin"], "pinned");
        assert_eq!(states["folder"], "snapshot");
        db.execute_batch("INSERT INTO pins VALUES('/',1);")?;
        let states = source.directory(&db, "/")?;
        assert_eq!(states["open"], "pinned");
        assert_eq!(states["whole"], "cached");
        db.execute_batch("UPDATE directories SET checked=-1")?;
        assert!(source.directory(&db, "/")?.is_empty());
        assert_eq!(
            Source::new(&cache, true, true).directory(&db, "/")?["pin"],
            "pinned"
        );
        Ok(())
    }

    #[test]
    fn folder_badges_require_the_whole_current_tree_and_prioritize_changes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let local = Local(tmp.path().join("remote"));
        fs::create_dir_all(local.0.join("A/nested"))?;
        fs::create_dir_all(local.0.join("AB"))?;
        fs::write(local.0.join("A/one"), "one")?;
        fs::write(local.0.join("A/nested/two"), "two")?;
        let cache = Cache::open(&tmp.path().join("state"), 100_000)?;
        cache.bind(&local)?;
        cache.store_directory("/", &local.list("/")?)?;
        cache.store_directory("/AB", &local.list("/AB")?)?;
        let source = Source::new(&cache, false, true);
        let root = || source.directory(&cache.lookup.lock(), "/");
        assert_eq!(root()?["A"], "unknown");
        assert_eq!(root()?["AB"], "cached");
        let listing = local.list("/A")?;
        cache.store_directory("/A", &listing)?;
        cache.acquire(&local, "/A/one", Some(&listing["one"]), false, false)?;
        cache.release("/A/one")?;
        assert_eq!(root()?["A"], "some");
        let nested = local.list("/A/nested")?;
        cache.store_directory("/A/nested", &nested)?;
        assert_eq!(root()?["A"], "partial");
        {
            let active = cache.downloads.start("/A");
            let transfer = cache.downloads.start("/A/nested/two");
            let second = cache.downloads.start("/A");
            assert_eq!(root()?["A"], "downloading");
            assert_eq!(root()?["AB"], "cached");
            assert_eq!(
                source.directory(&cache.lookup.lock(), "/A/nested")?["two"],
                "downloading"
            );
            drop((transfer, second));
            assert_eq!(root()?["A"], "downloading");
            drop(active);
            assert_eq!(root()?["A"], "partial");
        }
        cache
            .db
            .lock()
            .execute_batch("INSERT INTO pins VALUES('/A',0)")?;
        assert_eq!(
            source.directory(&cache.lookup.lock(), "/A")?["one"],
            "pinned"
        );
        assert_eq!(
            source.directory(&cache.lookup.lock(), "/A/nested")?["two"],
            "online"
        );
        assert_eq!(root()?["A"], "partial");
        cache.remove_pin("/A")?;
        cache.acquire(&local, "/A/nested/two", Some(&nested["two"]), false, false)?;
        cache.release("/A/nested/two")?;
        assert_eq!(root()?["A"], "cached");
        cache.db.lock().execute_batch(
            "INSERT INTO pending_moves VALUES('/AB/three','/A/nested/two','/AB','/A/nested',X'',NULL,'pending',NULL)",
        )?;
        assert_eq!(root()?["A"], "pending");
        {
            let _download = cache.downloads.start("/A");
            assert_eq!(root()?["A"], "pending");
        }
        assert_eq!(root()?["AB"], "pending");
        cache.db.lock().execute_batch("DELETE FROM pending_moves")?;
        cache
            .db
            .lock()
            .execute_batch("INSERT INTO pins VALUES('/A',1)")?;
        assert_eq!(root()?["A"], "pinned");
        cache
            .db
            .lock()
            .execute_batch("UPDATE files SET etag='old' WHERE path='/A/one'")?;
        assert_eq!(root()?["A"], "partial");
        cache
            .db
            .lock()
            .execute_batch("UPDATE files SET etag='old'")?;
        assert_eq!(root()?["A"], "online");
        let version = nested["two"].version.as_ref().unwrap();
        cache.db.lock().execute(
            "INSERT INTO ranges VALUES('/A/nested/two',?,?,0,1,'part',0,NULL)",
            params![version.id, version.etag],
        )?;
        assert_eq!(root()?["A"], "partial");
        cache.db.lock().execute_batch(
            "INSERT INTO pending_dirs VALUES('/A/nested/new','/A/nested',0,'queued')",
        )?;
        assert_eq!(root()?["A"], "pending");
        cache
            .db
            .lock()
            .execute_batch("UPDATE files SET state='locked' WHERE path='/A/nested/two'")?;
        assert_eq!(root()?["A"], "locked");
        assert_eq!(
            source.directory(&cache.lookup.lock(), "/A/nested")?["two"],
            "locked"
        );
        cache
            .db
            .lock()
            .execute_batch("UPDATE files SET state='conflict' WHERE path='/A/one'")?;
        assert_eq!(root()?["A"], "conflict");
        assert_eq!(root()?["AB"], "cached");
        Ok(())
    }

    #[test]
    fn replaced_and_unverified_directories_never_receive_green_checks() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let local = Local(tmp.path().join("remote"));
        fs::create_dir_all(local.0.join("A/empty"))?;
        let cache = Cache::open(&tmp.path().join("state"), 1000)?;
        cache.bind(&local)?;
        for path in ["/", "/A", "/A/empty"] {
            cache.store_directory(path, &local.list(path)?)?;
        }
        let source = Source::new(&cache, false, true);
        {
            let db = cache.lookup.lock();
            assert_eq!(source.directory(&db, "/")?["A"], "cached");
            let mut lookup = Availability::new(&db, false)?;
            lookup.remaining = 1;
            assert_eq!(
                lookup.folder("/A".into(), false, &HashSet::new())?,
                "unknown"
            );
            let mut lookup = Availability::new(&db, false)?;
            lookup.tree_bytes = 1;
            assert_eq!(
                lookup.folder("/A".into(), true, &HashSet::new())?,
                "snapshot"
            );
        }
        fs::rename(local.0.join("A"), local.0.join("old"))?;
        fs::create_dir(local.0.join("A"))?;
        cache.store_directory("/", &local.list("/")?)?;
        assert_eq!(source.directory(&cache.lookup.lock(), "/")?["A"], "unknown");
        assert!(cache.directory("/A/empty", Duration::MAX)?.is_none());
        Ok(())
    }

    #[test]
    fn removing_a_shortcut_after_one_timer_tick_refreshes_its_hints() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        let local = Local(tmp.path().join("remote"));
        fs::create_dir(&local.0)?;
        let mount = crate::fs::Mount::new(Box::new(local), cache, false, Duration::ZERO)?
            .with_shared_folders(true)?;
        let cache = &mount.cache;
        let mut source = mount.badges();
        source.started -= Duration::from_secs(30);
        let shared = source.shortcuts.as_ref().unwrap();
        let link = crate::drive::Shortcut {
            id: "alias".into(),
            drive: "drive".into(),
            folder: "folder".into(),
            destination: "Team".into(),
            owner: None,
        };
        let links = crate::drive::Shortcuts::from([("Team".into(), link)]);
        shared.publish(cache, "/", &Default::default(), &links)?;
        let ask = |previous: &Value| -> Result<Value> {
            let request = serde_json::to_vec(&json!(["/Team", previous, true]))?;
            Ok(serde_json::from_slice(
                &source.reply(&mut cache.lookup.lock(), &request)?,
            )?)
        };
        let before = ask(&Value::Null)?;
        assert_eq!(before[2]["shortcuts"]["inside"]["destination"], "Team");
        shared.publish(cache, "/", &Default::default(), &Default::default())?;
        let after = ask(&before[0])?;
        assert_ne!(before[0], after[0]);
        assert!(after[2]["shortcuts"].is_null());
        Ok(())
    }

    #[test]
    fn incoming_badges_recheck_disk_even_without_sql_changes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        let mut source = Source::new(&cache, false, true);
        source.shortcuts = Some(Default::default());
        let mut db = cache.lookup.lock();
        let mut ask = |source: &Source, previous: &Value| -> Result<Value> {
            let request = serde_json::to_vec(&json!(["/.shared-dest/key", previous, true]))?;
            Ok(serde_json::from_slice(&source.reply(&mut db, &request)?)?)
        };
        let initial = ask(&source, &Value::Null)?;
        assert!(ask(&source, &initial[0])?[1].is_null());
        source.started -= Duration::from_secs(30);
        assert!(ask(&source, &initial[0])?[1].is_object());
        Ok(())
    }

    #[test]
    fn offline_hints_refresh_without_database_writes() -> Result<()> {
        use std::sync::{Arc, mpsc};
        let tmp = tempfile::tempdir()?;
        let local = Local(tmp.path().join("remote"));
        fs::create_dir(&local.0)?;
        fs::write(local.0.join("cloud"), "data")?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.bind(&local)?;
        cache.store_directory("/", &local.list("/")?)?;
        let mut db = cache.lookup.lock();
        let link = Arc::new(crate::drive::Connectivity::default());
        let mut source = Source::new(&cache, false, true);
        source.connectivity = Some(link.clone());
        let mut ask = |previous: &Value| -> Result<Value> {
            let request = serde_json::to_vec(&json!(["/", previous, true]))?;
            Ok(serde_json::from_slice(&source.reply(&mut db, &request)?)?)
        };
        let initial = ask(&Value::Null)?;
        assert_eq!(initial[2]["offline"], false);
        link.manager(Some(false));
        let down = ask(&initial[0])?;
        assert_eq!(down[2]["offline"], true);
        assert_eq!(down[1]["cloud"], "online");
        link.manager(Some(true));
        assert!(ask(&down[0])?[1].is_null());
        let (tx, rx) = mpsc::channel();
        link.subscribe(move |down| {
            if !down {
                let _ = tx.send(());
            }
        });
        let drive: Arc<dyn Drive> = Arc::new(local);
        link.start_probes(Arc::downgrade(&drive))?;
        rx.recv_timeout(Duration::from_secs(3))?;
        let restored = ask(&down[0])?;
        assert_eq!(restored[2]["offline"], false);
        assert_eq!(restored[1], initial[1]);
        Ok(())
    }

    #[test]
    fn scoped_socket_tracks_journal_changes_and_rejects_traversal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let cache = Cache::open(&tmp.path().join("state"), 0)?;
        cache.scope.set("/work".into()).unwrap();
        cache.db.lock().execute_batch("
            INSERT INTO pending_dirs VALUES('/private','/',0,'conflict'),('/work/new','/work',0,'queued');
            INSERT INTO pending_moves VALUES('/work/file','/old','/work','/',X'',NULL,'conflict',NULL);
            INSERT INTO files VALUES('/work/edit','/work','blob',NULL,NULL,0,0,'interrupted',0);
            INSERT INTO local_dirs VALUES('/work/build','test');")?;
        let id = format!("test:{}", std::process::id());
        let server = Source::new(&cache, false, true).listen(&id)?;
        let addr = SocketAddr::from_abstract_name(format!(
            "pilvora.status.v1.{}.{id}",
            rustix::process::getuid().as_raw()
        ))?;
        let ask = |request: Value| -> Result<Value> {
            let mut socket = UnixStream::connect_addr(&addr)?;
            socket.set_read_timeout(Some(Duration::from_secs(2)))?;
            socket.write_all(&serde_json::to_vec(&request)?)?;
            socket.shutdown(Shutdown::Write)?;
            Ok(serde_json::from_reader(socket)?)
        };
        assert!(ask(json!(["/../", null])).is_err());
        let first = ask(json!(["/", null]))?;
        assert_eq!(
            first[1],
            json!({"file":"conflict","new":"pending","edit":"interrupted","build":"local"})
        );
        assert!(ask(json!(["/", first[0]]))?[1].is_null());
        // Transfers can start and fail without committing anything to SQLite.
        let transfer = cache.downloads.start("/work/file");
        let during = ask(json!(["/", first[0]]))?;
        assert_eq!(during[1]["file"], "conflict");
        drop(transfer);
        assert_eq!(ask(json!(["/", during[0]]))?[1], first[1]);
        cache
            .db
            .lock()
            .execute("UPDATE pending_dirs SET state='conflict'", [])?;
        assert_eq!(ask(json!(["/", first[0]]))?[1]["new"], "conflict");
        drop(server);
        assert!(UnixStream::connect_addr(&addr).is_err());
        Ok(())
    }
}
