//! Read-only, one directory per request. No FUSE locks, Graph calls, file
//! opens on the mount, or changes to the LRU when a desktop asks for status.
use crate::{
    cache::Cache,
    drive::{Version, split},
    scope,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Statement, params};
use rustix::event::{PollFd, PollFlags, poll};
use std::{
    collections::{BTreeMap, HashSet},
    io::{Read, Write},
    os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

type Badges = BTreeMap<String, &'static str>;

// Summaries need no timestamps. Avoid parsing RFC 3339 for every descendant.
#[derive(serde::Deserialize)]
struct Member {
    folder: bool,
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
         UNION ALL SELECT path,state FROM pending_dirs WHERE path>=?1 AND path<?2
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
            (_, "editing") if split(&path).0 == dir => "editing",
            _ => "pending",
        };
        result.insert(name.into(), label);
    }
    Ok(result)
}

pub(crate) struct Source {
    database: PathBuf,
    root: String,
    offline: bool,
    snapshots: bool,
}

impl Source {
    pub(crate) fn new(cache: &Cache, offline: bool, snapshots: bool) -> Self {
        Self {
            database: cache.blobs.with_file_name("index.sqlite"),
            root: cache.root().into(),
            offline,
            snapshots,
        }
    }

    fn directory(&self, db: &Connection, dir: &str) -> Result<Badges> {
        let local = db
            .prepare_cached("SELECT path FROM local_dirs")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        if local.iter().any(|p| Path::new(dir).starts_with(p)) {
            return Ok(Badges::new());
        }
        let mut result = changes(db, dir)?;
        let mut availability = Availability::new(db, self.offline)?;
        if self.snapshots
            && let Some(listing) = availability.children(dir, false)?
        {
            let pins = db
                .prepare_cached("SELECT path FROM pins WHERE complete=1")?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<HashSet<_>>>()?;
            let inherited = Path::new(dir)
                .ancestors()
                .any(|p| pins.contains(p.to_str().unwrap()));
            for (name, item) in listing {
                let path = format!("{}/{name}", dir.trim_end_matches('/'));
                if result.contains_key(&name) || local.contains(&path) {
                    continue;
                }
                let pinned = inherited || pins.contains(&path);
                let status = if item.folder {
                    availability.folder(path, pinned, &local)?
                } else {
                    availability.file(&path, item, pinned)?
                };
                result.insert(name, status);
            }
        }
        for row in db
            .prepare_cached("SELECT source FROM pending_moves WHERE source_parent=?")?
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
    fn reply(&self, db: &mut Connection, mut client: UnixStream) -> Result<()> {
        let peer = rustix::net::sockopt::socket_peercred(&client)?;
        ensure!(
            peer.uid == rustix::process::getuid(),
            "Unexpected status client"
        );
        let timeout = Duration::from_millis(250);
        client.set_read_timeout(Some(timeout))?;
        client.set_write_timeout(Some(timeout))?;
        let start = Instant::now();
        let mut data = Vec::new();
        let mut buf = [0; 4096];
        loop {
            let n = client.read(&mut buf)?;
            if n == 0 {
                break;
            }
            data.extend_from_slice(&buf[..n]);
            ensure!(
                data.len() <= 32768 && start.elapsed() < timeout,
                "Invalid status request"
            );
        }
        let (path, previous): (String, Option<i64>) = serde_json::from_slice(&data)?;
        let dir = scope::absolute(&self.root, &path)?;
        // data_version is comparable only on this connection. Sample before
        // the read so a concurrent commit can at worst cause an extra refresh.
        let version: i64 = db.pragma_query_value(None, "data_version", |r| r.get(0))?;
        let statuses = if previous == Some(version) {
            None
        } else {
            let tx = db.transaction()?;
            Some(self.directory(&tx, &dir)?)
        };
        let bytes = serde_json::to_vec(&(version, statuses))?;
        ensure!(bytes.len() <= 8 * 1024 * 1024, "Status response too large");
        let start = Instant::now();
        for chunk in bytes.chunks(32768) {
            ensure!(start.elapsed() < timeout, "Slow status client");
            client.write_all(chunk)?;
        }
        Ok(())
    }

    pub(crate) fn start(self, id: u64) -> Result<Server> {
        // A desktop in another mount namespace sees the same FUSE device
        // with a different mount ID. Look up the device without stat'ing
        // the root before the FUSE request loop has started.
        let table = std::fs::read("/proc/self/mountinfo")?;
        let id = id.to_string();
        for line in table.split(|&b| b == b'\n') {
            let mut fields = line.split(|&b| b == b' ');
            if fields.next() == Some(id.as_bytes())
                && let Some(device) = fields.nth(1)
            {
                return self.listen(std::str::from_utf8(device)?);
            }
        }
        anyhow::bail!("Mount no longer present")
    }

    fn listen(self, device: &str) -> Result<Server> {
        let uid = rustix::process::getuid().as_raw();
        let addr =
            SocketAddr::from_abstract_name(format!("onedrive-fuse.status.v1.{uid}.{device}"))?;
        let listener = UnixListener::bind_addr(&addr)?;
        listener.set_nonblocking(true)?;
        let mut db = Connection::open_with_flags(&self.database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(Duration::from_millis(100))?;
        let (stop, wake) = UnixStream::pair()?;
        let worker = thread::Builder::new()
            .name("onedrive-badges".into())
            .spawn(move || {
                let mut fds = [
                    PollFd::new(&listener, PollFlags::IN),
                    PollFd::new(&wake, PollFlags::IN),
                ];
                loop {
                    match poll(&mut fds, None) {
                        Err(rustix::io::Errno::INTR) => continue,
                        Err(_) => break,
                        Ok(_) if !fds[1].revents().is_empty() => break,
                        Ok(_) => {}
                    }
                    if let Ok((client, _)) = listener.accept() {
                        let _ = self.reply(&mut db, client);
                    }
                }
            })?;
        Ok(Server(stop, Some(worker)))
    }
}

pub(crate) struct Server(UnixStream, Option<thread::JoinHandle<()>>);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
        let _ = self.1.take().unwrap().join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::{Drive, Local};
    use serde_json::{Value, json};
    use std::{fs, net::Shutdown};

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
        let items = local.list("/")?;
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
                "INSERT INTO ranges VALUES(?,?,?,?,2,?,0)",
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
        let states = source.directory(&db, "/")?;
        assert_eq!(states["old"], "online");
        assert_eq!(states["part"], "partial");
        assert_eq!(states["whole"], "cached");
        assert_eq!(states["open"], "cached");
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
        cache.acquire(&local, "/A/nested/two", Some(&nested["two"]), false, false)?;
        cache.release("/A/nested/two")?;
        assert_eq!(root()?["A"], "cached");
        cache.db.lock().execute_batch(
            "INSERT INTO pending_moves VALUES('/AB/three','/A/nested/two','/AB','/A/nested',X'',NULL,'pending',NULL)",
        )?;
        assert_eq!(root()?["A"], "pending");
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
            "INSERT INTO ranges VALUES('/A/nested/two',?,?,0,1,'part',0)",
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
            "onedrive-fuse.status.v1.{}.{id}",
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
