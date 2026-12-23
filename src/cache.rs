use crate::drive::{Drive, Item, Listing, Version, error, split};
use anyhow::{Context, Result, bail, ensure};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::NamedTempFile;

pub struct Entry {
    pub path: String,
    pub blob: String,
    pub state: String,
    version: Option<Version>,
}

impl Entry {
    fn row(row: &Row) -> rusqlite::Result<Self> {
        let version = match row.get("id")? {
            Some(id) => Some(Version {
                id,
                etag: row.get("etag")?,
            }),
            None => None,
        };
        Ok(Self {
            path: row.get("path")?,
            blob: row.get("blob")?,
            state: row.get("state")?,
            version,
        })
    }
}

/// One caller per path at a time (enforced by the inode lock). The DB lock
/// serializes pinning against eviction, and never spans a network request.
pub struct Cache {
    _lock: File,
    db: Mutex<Connection>,
    blobs: PathBuf,
    limit: u64,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as i64
}

impl Cache {
    pub fn open(root: &Path, limit: u64) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)?;
        let m = root.metadata()?;
        ensure!(
            m.uid() == unsafe { libc::getuid() } && m.mode() & 0o077 == 0,
            "State directory must be private (mode 0700)"
        );
        let lock = File::options()
            .create(true)
            .append(true)
            .open(root.join("lock"))?;
        lock.try_lock().context("State directory already in use")?;
        let blobs = root.join("files");
        fs::create_dir_all(&blobs)?;
        let db = Connection::open(root.join("index.sqlite"))?;
        event!("cache opened limit_bytes={limit}");
        db.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS drive (identity TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS files (
                path TEXT PRIMARY KEY, parent TEXT NOT NULL, blob TEXT UNIQUE NOT NULL,
                id TEXT, etag TEXT, size INTEGER NOT NULL, touched INTEGER NOT NULL,
                state TEXT NOT NULL, pinned INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS by_parent ON files(parent,state);
            CREATE INDEX IF NOT EXISTS by_age ON files(touched) WHERE state='clean' AND pinned=0;
            UPDATE files SET pinned=0 WHERE pinned=1;
            UPDATE files SET state='interrupted' WHERE state='editing';
        ",
        )?;
        Ok(Self {
            _lock: lock,
            db: Mutex::new(db),
            blobs,
            limit,
        })
    }

    pub fn bind(&self, drive: &dyn Drive) -> Result<()> {
        let db = self.db.lock();
        let id = drive.identity();
        let stored: Option<String> = db
            .query_row("SELECT identity FROM drive", [], |r| r.get(0))
            .optional()?;
        match stored {
            Some(old) => ensure!(
                old == id,
                "State belongs to another drive or folder. Choose another --state."
            ),
            None => {
                db.execute("INSERT INTO drive VALUES (?)", [id])?;
            }
        }
        drop(db);
        drive.save_login()
    }

    fn get(db: &Connection, path: &str) -> Result<Option<Entry>> {
        Ok(db
            .query_row("SELECT * FROM files WHERE path=?", [path], Entry::row)
            .optional()?)
    }

    pub fn pending(&self) -> Result<Vec<Entry>> {
        let db = self.db.lock();
        let mut stmt = db.prepare("SELECT * FROM files WHERE state!='clean' ORDER BY path")?;
        Ok(stmt
            .query_map([], Entry::row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn unsynced(&self, path: &str) -> Result<Option<Item>> {
        let db = self.db.lock();
        let Some(entry) = Self::get(&db, path)?.filter(|e| e.state != "clean") else {
            return Ok(None);
        };
        let file = File::open(self.blobs.join(entry.blob)).context("Missing unsynced file")?;
        Ok(Some(Item::local(&file)?))
    }

    pub fn overlay(&self, parent: &str, entries: &mut Listing) -> Result<()> {
        let db = self.db.lock();
        let mut stmt = db.prepare("SELECT * FROM files WHERE parent=? AND state!='clean'")?;
        for row in stmt.query_map([parent], Entry::row)? {
            let e = row?;
            let f = File::open(self.blobs.join(e.blob)).context("Missing unsynced file")?;
            entries.insert(split(&e.path).1.into(), Item::local(&f)?);
        }
        Ok(())
    }

    /// On a hit the pin is acquired atomically with the lookup. On a miss
    /// only publish the new file after validating and syncing all its bytes.
    pub fn acquire(
        &self,
        drive: &dyn Drive,
        path: &str,
        remote: Option<&Item>,
        truncate: bool,
        write: bool,
    ) -> Result<File> {
        let version = remote.and_then(|m| m.version.as_ref());
        {
            let db = self.db.lock();
            if let Some(e) = Self::get(&db, path)? {
                let blob = self.blobs.join(&e.blob);
                let dirty = e.state != "clean";
                if dirty && write {
                    bail!(error(libc::EBUSY));
                }
                if dirty
                    || (version.is_some()
                        && version == e.version.as_ref()
                        && blob
                            .metadata()
                            .is_ok_and(|m| Some(m.len()) == remote.map(|r| r.size)))
                {
                    let file = OpenOptions::new().read(true).write(true).open(blob)?;
                    event!("cache hit unsynced={dirty}");
                    db.execute(
                        "UPDATE files SET touched=?, pinned=1 WHERE path=?",
                        params![now(), path],
                    )?;
                    return Ok(file);
                }
            }
        }
        let mut tmp = NamedTempFile::new_in(&self.blobs)?;
        let editing = remote.is_none() || truncate;
        event!("cache miss download={}", !editing);
        if !editing {
            drive.download(path, version.context("Missing version")?, tmp.as_file_mut())?;
            ensure!(
                Some(tmp.as_file().metadata()?.len()) == remote.map(|r| r.size),
                "Incomplete download"
            );
        }
        tmp.as_file().sync_all()?;
        File::open(&self.blobs)?.sync_all()?;
        let name = tmp.path().file_name().unwrap().to_str().unwrap();
        let db = self.db.lock();
        let old = Self::get(&db, path)?;
        db.execute(
            "INSERT OR REPLACE INTO files VALUES (?,?,?,?,?,?,?,?,1)",
            params![
                path,
                split(path).0,
                name,
                version.map(|v| &v.id),
                version.map(|v| &v.etag),
                i64::try_from(tmp.as_file().metadata()?.len())?,
                now(),
                if editing { "editing" } else { "clean" }
            ],
        )?;
        let (file, _) = tmp.keep()?;
        if let Some(old) = old {
            let _ = fs::remove_file(self.blobs.join(old.blob));
        }
        Ok(file)
    }

    pub fn start_edit(&self, path: &str) -> Result<()> {
        let n = self.db.lock().execute(
            "UPDATE files SET state='editing' WHERE path=? AND pinned=1 AND state IN ('clean','editing')",
            [path],
        )?;
        if n != 1 {
            bail!(error(libc::EBUSY));
        }
        Ok(())
    }

    pub fn interrupt(&self, path: &str) -> Result<()> {
        self.mark(path, "interrupted")
    }

    fn mark(&self, path: &str, state: &str) -> Result<()> {
        let n = self
            .db
            .lock()
            .execute("UPDATE files SET state=? WHERE path=?", [state, path])?;
        ensure!(n == 1, "Missing cache record");
        Ok(())
    }

    pub fn upload(&self, drive: &dyn Drive, path: &str) -> Result<Item> {
        let entry = Self::get(&self.db.lock(), path)?.context("Missing upload")?;
        ensure!(
            matches!(entry.state.as_str(), "editing" | "pending"),
            "Not eligible for upload"
        );
        let blob = self.blobs.join(entry.blob);
        let file = File::open(&blob)?;
        file.sync_all()?;
        self.mark(path, "pending")?;
        event!("upload pending");
        let item = drive
            .upload(path, entry.version.as_ref(), &blob)
            .inspect_err(|err| {
                let code = err
                    .downcast_ref::<io::Error>()
                    .and_then(io::Error::raw_os_error);
                if matches!(code, Some(libc::ESTALE | libc::EEXIST)) {
                    let _ = self.mark(path, "conflict");
                    event!("upload conflict; edit retained");
                } else {
                    event!("upload failed; edit retained");
                }
            })?;
        ensure!(item.size == file.metadata()?.len(), "Upload size mismatch");
        let v = item.version.as_ref().context("Missing new version")?;
        self.db.lock().execute(
            "UPDATE files SET state='clean',id=?,etag=?,size=?,touched=? WHERE path=?",
            params![v.id, v.etag, i64::try_from(item.size)?, now(), path],
        )?;
        event!("upload committed");
        Ok(item)
    }

    pub fn rescue(&self, path: &str, destination: &Path) -> Result<()> {
        let db = self.db.lock();
        let e = Self::get(&db, path)?.context("Unknown file")?;
        ensure!(
            e.state != "clean" && destination.file_name().is_some(),
            "Expected an unsynced file and a destination"
        );
        let blob = self.blobs.join(e.blob);
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut out = NamedTempFile::new_in(parent)?;
        io::copy(&mut File::open(&blob)?, &mut out)?;
        out.as_file().sync_all()?;
        out.persist_noclobber(destination)?;
        File::open(parent)?.sync_all()?;
        db.execute("DELETE FROM files WHERE path=?", [path])?;
        fs::remove_file(blob)?;
        Ok(())
    }

    pub fn release(&self, path: &str) -> Result<()> {
        self.db
            .lock()
            .execute("UPDATE files SET pinned=0 WHERE path=?", [path])?;
        self.evict()
    }

    pub fn evict(&self) -> Result<()> {
        let db = self.db.lock();
        let mut total: i64 = db.query_row(
            "SELECT coalesce(sum(size),0) FROM files WHERE state='clean'",
            [],
            |r| r.get(0),
        )?;
        while total > i64::try_from(self.limit)? {
            let victim: Option<(String,i64)> = db.query_row(
                "SELECT blob,size FROM files WHERE state='clean' AND pinned=0 ORDER BY touched LIMIT 1",
                [], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
            let Some((blob, size)) = victim else { break };
            let file = self.blobs.join(&blob);
            if file.try_exists()? {
                fs::remove_file(file)?;
            }
            db.execute("DELETE FROM files WHERE blob=?", [blob])?;
            total -= size;
            event!("cache evicted bytes={size}");
        }
        Ok(())
    }
}
